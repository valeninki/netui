# netui-helper and netui with the real systemd, networkd, resolved, polkit, iwd and dbus-broker,
# on simulated Wi-Fi with two access points. It runs in the Nix sandbox, needs KVM and cannot
# reach the host's network. It takes about 25 minutes, as it waits for the real time limits of
# the helper.
#
#   nix build -L .#checks.x86_64-linux.netui-helper-vm
{ pkgs, module }:
let
  python = pkgs.python3.withPackages (ps: [ ps.jeepney ]);

  passphrase = "netui-test-passphrase";
  # The second network. Its name has to be quoted and escaped in a .network file, and spells
  # out the first one if it is not.
  hostile = ''x" "Home *'';
  hostileHex = "78222022486f6d65202a";

  accessPoint =
    name: interface: channel: ssid:
    pkgs.writeText "hostapd-${name}.conf" ''
      interface=${interface}
      ssid=${ssid}
      hw_mode=g
      channel=${toString channel}
      wpa=2
      wpa_key_mgmt=WPA-PSK
      rsn_pairwise=CCMP
      wpa_passphrase=${passphrase}
    '';

  # Connected to only when the test says so.
  knownNetwork = pkgs.writeText "known-network" ''
    [Security]
    Passphrase=${passphrase}

    [Settings]
    AutoConnect=false
  '';

  # In the network namespace of the access points, which the rest of the machine cannot see.
  atAccessPoints = command: {
    wantedBy = [ "multi-user.target" ];
    requires = [ "access-points.service" ];
    after = [ "access-points.service" ];
    serviceConfig = {
      NetworkNamespacePath = "/run/netns/ap";
      ExecStart = command;
    };
  };
in
pkgs.testers.runNixOSTest {
  name = "netui-helper";

  nodes.machine =
    { lib, ... }:
    {
      imports = [ module ];
      programs.netui.enable = true;
      virtualisation.vlans = [ 1 ];
      virtualisation.memorySize = 2048;
      virtualisation.cores = 2;

      boot.kernelModules = [ "mac80211_hwsim" ];
      boot.extraModprobeConfig = "options mac80211_hwsim radios=3";

      networking.useNetworkd = true;
      networking.useDHCP = false;
      networking.interfaces = lib.mkForce { };
      networking.wireless.iwd.enable = true;
      services.resolved.enable = true;
      services.resolved.settings.Resolve.FallbackDNS = [ "" ];
      services.dbus.implementation = "broker";

      # The user's own files.
      systemd.network.networks."30-eth1" = {
        matchConfig.Name = "eth1";
        linkConfig.RequiredForOnline = "no";
      };
      systemd.network.networks."80-wlan" = {
        matchConfig.Name = "wlan0";
        networkConfig.DHCP = "yes";
        linkConfig.RequiredForOnline = "no";
      };
      environment.etc."systemd/network/80-wlan.network.d/10-metric.conf".text = ''
        [DHCPv4]
        RouteMetric=600
      '';

      systemd.tmpfiles.settings."10-iwd" = {
        "/var/lib/iwd".d.mode = "0700";
        "/var/lib/iwd/Home.psk".C = {
          mode = "0600";
          argument = "${knownNetwork}";
        };
        "/var/lib/iwd/=${hostileHex}.psk".C = {
          mode = "0600";
          argument = "${knownNetwork}";
        };
      };

      systemd.services.access-points = {
        # Before iwd starts, so that it never sees the radios of the access points.
        wantedBy = [ "multi-user.target" ];
        requiredBy = [ "iwd.service" ];
        before = [ "iwd.service" ];
        after = [ "systemd-modules-load.service" ];
        path = [
          pkgs.iproute2
          pkgs.iw
          pkgs.systemd
        ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
        };
        script = ''
          ip netns add ap
          for radio in wlan1 wlan2; do
            until [ -e /sys/class/net/$radio/phy80211 ]; do sleep 0.1; done
          done
          udevadm settle
          for radio in wlan1 wlan2; do
            iw phy "$(cat /sys/class/net/$radio/phy80211/name)" set netns name ap
          done
          ip -n ap addr add 192.168.1.1/24 dev wlan1
          ip -n ap addr add 192.168.2.1/24 dev wlan2
        '';
      };
      systemd.services.hostapd-ap = atAccessPoints (
        "${pkgs.hostapd}/bin/hostapd "
        + "${accessPoint "home" "wlan1" 1 "Home"} ${accessPoint "hostile" "wlan2" 6 hostile}"
      );
      # DHCP, and DNS without TLS. Its log shows every query that was sent in plain text.
      systemd.services.dnsmasq-ap = atAccessPoints (
        "${pkgs.dnsmasq}/bin/dnsmasq --keep-in-foreground --conf-file=/dev/null --user=root "
        + "--no-resolv --no-hosts --address=/example/192.0.2.53 --log-queries --log-facility=- "
        + "--bind-dynamic --interface=wlan1 --interface=wlan2 --dhcp-leasefile=/tmp/leases "
        + "--dhcp-range=192.168.1.100,192.168.1.199 --dhcp-range=192.168.2.100,192.168.2.199"
      );

      users.users.alice.isNormalUser = true;
      users.users.bob.isNormalUser = true;
      # An administrator, who is asked for the password.
      users.users.carol = {
        isNormalUser = true;
        extraGroups = [ "wheel" ];
        password = "carol-password";
      };
      security.polkit.extraConfig = ''
        polkit.addRule(function(action, subject) {
          if (action.id == "dev.valentinus.netui1.change-profile" && subject.user == "alice")
            return polkit.Result.YES;
        });
        // For the parts that are not about the password.
        polkit.addRule(function(action, subject) {
          var actions = [
            "dev.valentinus.netui1.change-profile",
            "org.freedesktop.resolve1.set-dns-over-tls"
          ];
          if (subject.user == "carol" && actions.indexOf(action.id) >= 0) {
            try {
              polkit.spawn(["${pkgs.coreutils}/bin/test", "-e", "/run/allow-carol"]);
              return polkit.Result.YES;
            } catch (error) {}
          }
        });
      '';

      environment.etc."client.py".source = ./client.py;
      environment.systemPackages = [
        python
        pkgs.dbus
        pkgs.tmux
      ];
    };

  testScript = ''
    import json
    import re

    d = "/run/systemd/network"
    client = "${python}/bin/python3 /etc/client.py"
    helper = "netui-helper.service"
    tmux = "tmux -S /tmp/carol.sock"

    home = "Home".encode().hex()
    hostile = "${hostileHex}"

    eth_profile = f"{d}/00-netui-ether-eth1.network"

    def wifi_profile(ssid):
        return f"{d}/00-netui-wifi-{ssid}-wlan0.network"

    def apply(interface, ssid="-", address="-", gateway="-", dns="-", mode=0):
        return f"apply {interface} {ssid} {address} {gateway} {dns} {mode}"

    eth = apply("eth1", address="192.0.2.10/24", gateway="192.0.2.1", dns="9.9.9.9", mode=2)

    # The answer to a call that a helper can no longer carry out.
    stopping = "error dev.valentinus.netui1.Error.Stopping "

    def home_at(address):
        return apply("wlan0", home, address, "192.168.1.1", "192.168.1.1")

    class Caller:
        """client.py, on a bus connection of its own."""

        count = 0

        def __init__(self, user=None):
            Caller.count += 1
            self.name = f"caller{Caller.count}"
            self.sent = 0
            machine.succeed(f"rm -rf /tmp/{self.name}")
            if user is None:
                # In the login session of carol.
                machine.succeed(f"{tmux} new-window -d -n {self.name} '{client} {self.name}; sleep 3600'")
            else:
                machine.succeed(f"systemd-run --unit={self.name} --uid={user} {client} {self.name}")
            machine.wait_until_succeeds(f"grep -qx ready /tmp/{self.name}/out", timeout=60)

        def send(self, command):
            self.sent += 1
            machine.succeed(f"echo '{command}' > /tmp/{self.name}/in")
            return self.sent

        def answer(self, number, timeout=60):
            line = f"grep -E '^{number} (ok|error)' /tmp/{self.name}/out"
            answer = machine.wait_until_succeeds(line, timeout=timeout).strip()
            print(f"{self.name}: {answer}")
            return answer.split(" ", 1)[1]

        def ok(self, command):
            answer = self.answer(self.send(command))
            assert answer == "ok", f"{command}: {answer}"

        def fails(self, command, text):
            answer = self.answer(self.send(command))
            assert answer.startswith("error") and text in answer, f"{command}: {answer}"

        def crash(self):
            machine.succeed(f"systemctl kill -s KILL {self.name}")

        def stop(self):
            machine.succeed(f"systemctl stop {self.name}")

        def screen(self):
            return machine.succeed(f"{tmux} capture-pane -p -J -t {self.name}")

        def wait_screen(self, text, timeout=60):
            """Shows the screen if the text does not come."""
            for _ in range(timeout):
                if text in self.screen():
                    return
                machine.sleep(1)
            raise Exception(f"no {text!r}:\n{self.screen()}")

        def press(self, keys):
            machine.succeed(f"{tmux} send-keys -t {self.name} {keys}")

    def show(prop):
        return machine.succeed(f"systemctl show -P {prop} {helper}").strip()

    def has_address(interface, address):
        out = machine.succeed(f"ip -4 -o address show dev {interface}")
        return re.search(f" {address}", out) is not None

    def wait_address(interface, address, timeout=30):
        machine.wait_until_succeeds(f"ip -4 -o address show dev {interface} | grep -qE ' {address}'", timeout=timeout)

    def wait_no_address(interface, address, timeout=30):
        machine.wait_until_fails(f"ip -4 -o address show dev {interface} | grep -qE ' {address}'", timeout=timeout)

    def network_file(interface):
        return json.loads(machine.succeed(f"networkctl --json=short status {interface}"))["NetworkFile"]

    def no_profiles():
        out = machine.succeed(f"ls -A {d} 2>/dev/null || true")
        assert "00-netui" not in out, out

    def readable(profile):
        machine.succeed(f"runuser -u systemd-network -- sh -c 'cat {profile} && cat {profile}.d/*.conf {profile}.d/base >/dev/null'")
        print(machine.succeed(f"stat -c '%a %U %n' {d} {profile}.d {profile}.d/*"))

    def boot():
        for unit in ["systemd-networkd", "systemd-resolved", "hostapd-ap", "dnsmasq-ap", "iwd", "multi-user.target"]:
            machine.wait_for_unit(unit)

    def find_network(ssid):
        # The path of a network has the numbers of the radio and the adapter before the name.
        return f"busctl tree --list net.connman.iwd | grep -E '/[0-9]+/[0-9]+/{ssid}_psk$'"

    def connect(ssid):
        find = find_network(ssid)
        network = machine.wait_until_succeeds(f"iwctl station wlan0 scan >/dev/null 2>&1; {find}", timeout=60).strip()
        machine.wait_until_succeeds(f"busctl call net.connman.iwd {network} net.connman.iwd.Network Connect", timeout=60)

    def check_logs():
        print(machine.succeed(f"journalctl -b -u {helper} --no-pager"))
        machine.fail("journalctl -b -u systemd-networkd | grep -i 'permission denied'")
        machine.fail("journalctl -b | grep -iE 'netui.*(SECCOMP|SIGSYS|status=31)'")

    def hold(command=eth):
        caller = Caller("alice")
        caller.ok(command)
        return caller

    boot()

    with subtest("the module installs it, and nothing runs yet"):
        assert show("ActiveState") == "inactive"
        assert show("StartLimitIntervalUSec") == "0"
        assert show("Restart") == "on-failure"
        action = machine.succeed("runuser -u bob -- pkaction --verbose --action-id dev.valentinus.netui1.change-profile")
        print(action)
        for who, answer in [("any", "auth_admin"), ("inactive", "auth_admin"), ("active", "auth_admin_keep")]:
            assert re.search(f"implicit {who}: +{answer}\n", action), action
        print(machine.succeed("ls -ld /run/systemd/network || true"))

    with subtest("bus policy and polkit"):
        caller = Caller("bob")
        caller.fails(eth, "InteractiveAuthorizationRequired")
        caller.stop()
        status, out = machine.execute(
            "runuser -u alice -- busctl call org.freedesktop.DBus /org/freedesktop/DBus "
            "org.freedesktop.DBus RequestName su dev.valentinus.netui1 0 2>&1"
        )
        print(out)
        assert status != 0 and "denied" in out.lower(), out
        assert not has_address("eth1", "192.0.2.10/24")
        no_profiles()

    with subtest("apply under the unit's UMask, networkd reads it"):
        caller = hold()
        assert show("UMask") == "0022"
        readable(eth_profile)
        wait_address("eth1", "192.0.2.10/24")
        assert network_file("eth1") == eth_profile
        machine.succeed("resolvectl dnsovertls eth1 | grep -q yes")
        pid = show("MainPID")
        print(machine.succeed(f"grep -E '^(Uid|CapEff|CapBnd|NoNewPrivs|Seccomp|Umask):' /proc/{pid}/status"))
        machine.succeed(f"grep -q 'CapEff:.0000000000000000' /proc/{pid}/status")
        machine.succeed(f"test $(readlink /proc/{pid}/ns/net) != $(readlink /proc/1/ns/net)")

    with subtest("a caller that crashes is undone"):
        caller.crash()
        machine.wait_until_fails(f"test -e {eth_profile}", timeout=30)
        wait_no_address("eth1", "192.0.2.10/24")

    with subtest("keep, idle exit, remove"):
        caller = hold()
        caller.ok("keep")
        caller.stop()
        machine.fail(f"test -e {eth_profile}.d/not-kept")
        machine.wait_until_succeeds(f"test $(systemctl show -P ActiveState {helper}) = inactive", timeout=100)
        print(show("Result"), show("NRestarts"))
        assert show("Result") == "success" and show("NRestarts") == "0"
        machine.succeed(f"test -e {eth_profile}")
        assert has_address("eth1", "192.0.2.10/24")
        caller = hold("remove eth1 -")
        caller.stop()
        machine.fail(f"test -e {eth_profile}")
        wait_no_address("eth1", "192.0.2.10/24")

    with subtest("a killed helper is restarted and undoes"):
        for attempt in range(3):
            caller = hold()
            old = show("MainPID")
            machine.succeed(f"kill -9 {old}")
            machine.wait_until_fails(f"test -e {eth_profile}", timeout=60)
            machine.wait_until_succeeds(f"p=$(systemctl show -P MainPID {helper}); test $p != 0 -a $p != {old}", timeout=60)
            wait_no_address("eth1", "192.0.2.10/24")
            caller.stop()
        print("restarts:", show("NRestarts"))

    with subtest("stopping the unit undoes"):
        caller = hold()
        machine.succeed(f"systemctl stop {helper}")
        machine.fail(f"test -e {eth_profile}")
        caller.stop()

    with subtest("also readable under UMask=0077, with the directory made anew"):
        override = "/run/systemd/system/netui-helper.service.d"
        machine.succeed(f"mkdir -p {override}")
        machine.succeed(f"printf '[Service]\nUMask=0077\n' > {override}/umask.conf")
        machine.succeed(f"systemctl daemon-reload && systemctl stop {helper} && rm -rf {d}")
        caller = hold()
        assert show("UMask") == "0077"
        readable(eth_profile)
        machine.succeed(f"test $(stat -c %a {d}) = 755 -a $(stat -c %a {eth_profile}.d/99-netui.conf) = 644")
        wait_address("eth1", "192.0.2.10/24")
        caller.stop()
        machine.wait_until_fails(f"test -e {eth_profile}", timeout=30)
        machine.succeed(f"rm -r {override} && systemctl daemon-reload && systemctl stop {helper}")

    with subtest("the polkit password prompt"):
        # A real login, so that polkit sees an active local session, as with netui.
        machine.wait_until_tty_matches("1", "login: ")
        machine.send_chars("carol\n")
        machine.wait_until_tty_matches("1", "Password: ")
        machine.send_chars("carol-password\n")
        machine.wait_until_tty_matches("1", r"carol@machine")
        machine.send_chars(f"{tmux} new-session -d -x 200 -y 50\n")
        machine.wait_for_file("/tmp/carol.sock")
        print(machine.succeed("loginctl list-sessions"))

        def ask():
            caller = Caller()
            caller.ok("agent")
            number = caller.send(eth)
            caller.wait_screen("Password:")
            print(caller.screen())
            assert "change the settings of a network" in caller.screen()
            # Nothing happens before the answer.
            no_profiles()
            return caller, number

        def unchanged():
            machine.sleep(3)
            no_profiles()
            assert not has_address("eth1", "192.0.2.10/24")

        # Denied: a wrong password.
        caller, number = ask()
        caller.press("not-the-password Enter")
        answer = caller.answer(number)
        assert "AccessDenied" in answer, answer
        print(caller.screen())
        unchanged()

        # Cancelled by the person: Ctrl-C ends the agent.
        caller, number = ask()
        caller.press("C-c")
        answer = caller.answer(number)
        assert "AccessDenied" in answer, answer
        unchanged()

        # Cancelled by the caller: Revert takes the question back.
        caller, number = ask()
        revert = caller.send("revert")
        assert caller.answer(revert) == "ok"
        answer = caller.answer(number)
        assert "Canceled before it was authorized" in answer, answer
        machine.sleep(1)
        print(caller.screen())
        caller.press("carol-password Enter")
        unchanged()

        # The helper is stopped while the question is open.
        caller, number = ask()
        machine.succeed(f"systemctl stop {helper}")
        answer = caller.answer(number)
        assert stopping in answer, answer
        assert show("Result") == "success"
        machine.sleep(1)
        print(caller.screen())
        caller.press("carol-password Enter")
        unchanged()

        # Accepted.
        caller, number = ask()
        caller.press("carol-password Enter")
        assert caller.answer(number) == "ok"
        wait_address("eth1", "192.0.2.10/24")
        caller.ok("keep")
        cleanup = hold("remove eth1 -")
        cleanup.stop()
        no_profiles()

    a = "192.168.1.50/24"
    b = "192.168.1.60/24"

    with subtest("a Wi-Fi profile applies to one SSID only"):
        connect(home)
        wait_address("wlan0", r"192\.168\.1\.1[0-9][0-9]/24")
        assert network_file("wlan0").endswith("/80-wlan.network")

        wifi = hold(home_at(a))
        wait_address("wlan0", a)
        wait_no_address("wlan0", r"192\.168\.1\.1[0-9][0-9]/24")
        assert network_file("wlan0") == wifi_profile(home)
        readable(wifi_profile(home))
        route = machine.succeed("ip -4 route show default dev wlan0")
        # The metric of the user's drop-in.
        assert "via 192.168.1.1" in route and "metric 600" in route, route
        machine.succeed("resolvectl dns wlan0 | grep -q ': 192.168.1.1$'")
        wifi.ok("keep")

        # Saved while another network is connected, which it must not disturb.
        wifi.ok(apply("wlan0", hostile, "192.168.2.50/24", "192.168.2.1"))
        machine.sleep(3)
        assert network_file("wlan0") == wifi_profile(home)
        assert has_address("wlan0", a)
        wifi.ok("keep")
        print(machine.succeed(f"cat {wifi_profile(hostile)}.d/99-netui.conf"))

        connect(hostile)
        wait_address("wlan0", "192.168.2.50/24")
        assert network_file("wlan0") == wifi_profile(hostile)
        connect(home)
        wait_address("wlan0", a)
        assert network_file("wlan0") == wifi_profile(home)

        # Without its profile, the other network is left to the user's file.
        wifi.ok(f"remove wlan0 {hostile}")
        connect(hostile)
        wait_address("wlan0", r"192\.168\.2\.1[0-9][0-9]/24")
        assert network_file("wlan0").endswith("/80-wlan.network")
        connect(home)
        wait_address("wlan0", a)
        wifi.stop()

    def change():
        caller = hold(home_at(b))
        wait_address("wlan0", b)
        wait_no_address("wlan0", a)
        return caller

    def assert_back(timeout=30):
        wait_address("wlan0", a, timeout)
        wait_no_address("wlan0", b)
        assert network_file("wlan0") == wifi_profile(home)
        machine.fail(f"test -e {wifi_profile(home)}.d/not-kept")

    with subtest("keep"):
        caller = change()
        caller.ok("keep")
        caller.stop()
        machine.sleep(3)
        assert has_address("wlan0", b)
        caller = hold(home_at(a))
        caller.ok("keep")
        caller.stop()
        wait_address("wlan0", a)

    with subtest("revert"):
        caller = change()
        caller.ok("revert")
        assert_back()
        caller.fails("keep", "no change of yours")
        caller.stop()

    with subtest("the trial timeout, with the real limit of 3 minutes"):
        caller = change()
        machine.sleep(170)
        assert has_address("wlan0", b), "undone too early"
        assert_back(timeout=30)
        caller.fails("keep", "no change of yours")
        caller.stop()

    with subtest("a caller that crashes leaves the kept Wi-Fi profile"):
        caller = change()
        caller.crash()
        assert_back()

    with subtest("a helper that crashes leaves the kept Wi-Fi profile"):
        caller = change()
        machine.succeed(f"kill -9 {show('MainPID')}")
        assert_back(timeout=90)
        caller.fails("keep", "no change of yours")
        caller.stop()

    class Netui(Caller):
        """netui itself, in the login session of carol."""

        def __init__(self, shows="Home"):
            Caller.count += 1
            self.name = f"netui{Caller.count}"
            machine.succeed(f"{tmux} new-window -d -n {self.name} 'netui; echo ended with $?; sleep 3600'")
            self.wait_screen(shows)
            self.pid = machine.succeed("pgrep -n -x netui").strip()

        def connections(self, screen):
            """The left pane. The right one has the links of networkd, and calls wlan0 [Wi-Fi] too."""
            rows = [line.split("││")[0] for line in screen.splitlines() if "││" in line]
            assert rows, f"no panes:\n{screen}"
            return "\n".join(rows)

        def wait_not_on_screen(self, text, timeout):
            for _ in range(timeout):
                screen = self.screen()
                if text not in screen:
                    return
                machine.sleep(1)
            raise Exception(f"still {text!r}:\n{screen}")

        def press_when_idle(self, key):
            """While netui scans, it only says that it is busy (B13)."""
            for _ in range(60):
                self.press(key)
                machine.sleep(1)
                if "Please wait..." not in self.screen():
                    return
            raise Exception(f"still busy:\n{self.screen()}")

        def select(self, name):
            """Moves to the row of a connection."""
            for _ in range(10):
                if re.search(rf"> \[\S+\] +{name} ", self.screen()):
                    return
                self.press("Down")
                machine.sleep(1)
            raise Exception(f"no row for {name}:\n{self.screen()}")

        def edit(self, name):
            """Opens the editor. It shows the profile that netui knows about."""
            for _ in range(10):
                self.press_when_idle("e")
                screen = self.screen()
                if f"Connection Profile: {name} " in screen:
                    return
                # Without an editor, Escape would quit.
                if "Connection Profile: " in screen:
                    self.press("Escape")
                    machine.sleep(1)
                self.press("Down")
            raise Exception(f"no row for {name}:\n{self.screen()}")

        def edit_home(self):
            self.edit("Home on wlan0")

        def value(self, field):
            """What the open editor shows, up to the first space."""
            found = re.search(rf"{field} *: ([\w./]*)", self.screen())
            assert found, f"no field {field}:\n{self.screen()}"
            return found[1]

        def assert_shows(self, address, gateway, dns, mode):
            shown = [self.value(field) for field in ["Method", "IP address/CIDR", "Gateway", "DNS servers", "DoT mode"]]
            assert shown == ["Static", address, gateway, dns, mode], shown

        def fill(self, address="", gateway="", dns="", mode="Default"):
            """Replaces what the editor shows, which has just been opened."""

            def choose(field, value):
                for _ in range(3):
                    if self.value(field) == value:
                        return
                    self.press("Right")
                    machine.sleep(1)
                assert self.value(field) == value, self.screen()

            def write(text):
                self.press("-N 60 BSpace")
                if text:
                    self.press(f"-l '{text}'")
                self.press("Down")

            choose("Method", "Static" if address else "DHCP")
            self.press("Down")
            if address:
                write(address)
                write(gateway)
            write(dns)
            choose("DoT mode", mode)
            print(self.screen())

        def save(self, name, **settings):
            self.edit(name)
            self.fill(**settings)
            self.press("Enter")

        def choose_strict(self):
            self.save("Home on wlan0", mode="Strict")
            self.wait_screen("Profile saved")

        def wait_log(self, text):
            """The log has the whole text of a status that the footer cuts off."""
            self.press("l")
            self.wait_screen("Log, newest last")
            self.wait_screen(text)
            print(self.screen())
            self.press("l")
            machine.sleep(1)

        def quit(self):
            self.press("q")
            self.wait_screen("ended with 0")

        def connect(self):
            self.press_when_idle("Enter")

    class Agent(Caller):
        """pkttyagent for one process, in the login session of carol."""

        def __init__(self, pid):
            Caller.count += 1
            self.name = f"agent{Caller.count}"
            self.answered = 0
            machine.succeed(f"{tmux} new-window -d -n {self.name} 'pkttyagent --process {pid}; sleep 3600'")
            machine.sleep(2)

        def type_password(self):
            self.press("carol-password Enter")
            self.answered += 1

        def answer_until(self, netui, text):
            """Types the password as often as it is asked for, until netui shows the text."""
            for _ in range(60):
                asked = machine.succeed(f"{tmux} capture-pane -p -J -S - -t {self.name}").count("Password:")
                if asked > self.answered:
                    self.type_password()
                if text in netui.screen():
                    return
                machine.sleep(1)
            raise Exception(f"no {text!r}:\n{netui.screen()}\n{self.screen()}")

    def forget_passwords():
        """polkit remembers them for some minutes."""
        machine.execute("rm /run/allow-carol")
        machine.succeed("systemctl restart polkit")

    def leave_home():
        machine.execute("iwctl station wlan0 disconnect")
        machine.wait_until_succeeds("iwctl station wlan0 show | grep -q disconnected", timeout=30)

    def dot():
        return machine.succeed("resolvectl dnsovertls wlan0").rsplit(":", 1)[1].strip()

    def marker():
        return machine.succeed("cat /run/user/$(id -u carol)/netui/unkept-dot-wlan0 2>/dev/null || true").strip()

    with subtest("netui undoes a DoT mode where networkd does not manage the link"):
        # The editor would show it, and it could not be used there.
        hold(f"remove wlan0 {home}").stop()
        unmanaged = f"{d}/00-a-unmanaged.network"
        machine.succeed(f"printf '[Match]\nName=wlan0\n[Link]\nUnmanaged=yes\n' > {unmanaged}")
        machine.succeed("networkctl reload")
        machine.wait_until_succeeds("networkctl --json=short status wlan0 | grep -q '\"AdministrativeState\":\"unmanaged\"'", timeout=30)
        machine.succeed("touch /run/allow-carol")

        def ask(before):
            """netui has set Strict, and asks whether to keep it."""
            leave_home()
            machine.succeed("resolvectl revert wlan0")
            if before == "opportunistic":
                machine.succeed("resolvectl dnsovertls wlan0 opportunistic")
            assert dot() == before
            netui = Netui()
            netui.choose_strict()
            netui.connect()
            netui.wait_screen("Keep DoT strict on wlan0?")
            assert dot() == "yes"
            print("marker:", marker())
            assert f'"before":"{before if before != "no" else ""}"' in marker()
            return netui

        # The global mode is "no", and netui itself cannot set "opportunistic".
        for before, end in [
            ("opportunistic", "n"),
            ("no", "C-c"),
            ("opportunistic", "C-c"),
            ("opportunistic", "TERM"),
            ("no", "HUP"),
            ("no", "KILL"),
            ("opportunistic", "KILL"),
        ]:
            netui = ask(before)
            if end in ["n", "C-c"]:
                netui.press(end)
            else:
                machine.succeed(f"kill -{end} {netui.pid}")
            if end == "KILL":
                netui.wait_screen("ended with 137")
                assert dot() == "yes" and marker()
                netui = Netui()
                netui.wait_screen("DoT mode of wlan0 undone, because nobody had kept it")
            elif end == "n":
                netui.wait_screen("Profile undone. Connected to Home")
            else:
                netui.wait_screen("ended with")
            print(netui.screen())
            assert dot() == before, f"{end}: {dot()} instead of {before}"
            assert marker() == "", f"{end}: {marker()}"
            if end in ["n", "KILL"]:
                netui.quit()

    with subtest("the undo of a signal does not ask for the password again"):
        forget_passwords()
        leave_home()
        machine.succeed("resolvectl dnsovertls wlan0 opportunistic")
        netui = Netui()
        netui.choose_strict()
        agent = Agent(netui.pid)
        netui.connect()
        agent.wait_screen("Password:")
        agent.type_password()
        netui.wait_screen("Keep DoT strict on wlan0?")
        assert dot() == "yes"
        machine.succeed(f"kill -TERM {netui.pid}")
        netui.wait_screen("ended with")
        print(netui.screen())
        print(agent.screen())
        assert dot() == "opportunistic" and marker() == "", f"{dot()} {marker()}"
        machine.succeed("resolvectl revert wlan0")

    with subtest("a password that is typed too late does nothing"):
        # resolved gives up on polkit after 25 seconds, long before netui does. And polkit drops
        # the question if the connection that has asked is closed, which netui relies on (K9).
        for end in ["resolved gives up", "netui is gone"]:
            forget_passwords()
            leave_home()
            assert dot() == "no"
            netui = Netui()
            netui.choose_strict()
            agent = Agent(netui.pid)
            netui.connect()
            agent.wait_screen("Password:")
            assert marker()
            if end == "netui is gone":
                machine.succeed(f"kill -KILL {netui.pid}")
                netui.wait_screen("ended with 137")
                machine.sleep(2)
            else:
                # resolved is still running, so that is what netui must not blame.
                netui.wait_screen("no answer from polkit, maybe nobody typed the password in time", timeout=150)
                machine.succeed("systemctl is-active systemd-resolved")
            print(netui.screen())
            assert dot() == "no"
            agent.type_password()
            machine.sleep(5)
            print(agent.screen())
            assert "AUTHENTICATION COMPLETE" not in agent.screen()
            assert dot() == "no", f"{end}: the late password has set the mode"
            if end != "netui is gone":
                netui.quit()
            # The next one makes sure, and does not need a password for that.
            netui = Netui()
            for _ in range(30):
                if marker() == "":
                    break
                machine.sleep(1)
            print(netui.screen())
            assert marker() == "" and dot() == "no", f"{end}: {dot()} {marker()}"
            netui.quit()

    with subtest("saved defaults replace a profile that was kept before"):
        machine.succeed(f"rm {unmanaged}")
        machine.succeed("networkctl reload")
        machine.wait_until_fails("networkctl --json=short status wlan0 | grep -q '\"AdministrativeState\":\"unmanaged\"'", timeout=30)
        machine.succeed("touch /run/allow-carol")
        caller = hold(home_at(a))
        caller.ok("keep")
        caller.stop()
        leave_home()
        netui = Netui()
        netui.edit_home()
        netui.assert_shows(a, "192.168.1.1", "192.168.1.1", "Default")
        netui.fill()
        netui.press("Enter")
        netui.wait_screen("Profile saved")
        netui.connect()
        netui.wait_screen("Keep the default settings on wlan0?")
        print(netui.screen())
        wait_address("wlan0", r"192\.168\.1\.1[0-9][0-9]/24")
        assert not has_address("wlan0", a)
        netui.press("n")
        netui.wait_screen("Profile undone. Connected to Home")
        assert_back()

        leave_home()
        # Until netui knows, Enter would disconnect.
        machine.sleep(3)
        netui.connect()
        netui.wait_screen("Keep the default settings on wlan0?")
        netui.press("y")
        netui.wait_screen("profile removed")
        print(netui.screen())
        netui.quit()
        machine.fail(f"test -e {wifi_profile(home)}")
        machine.sleep(3)
        assert not has_address("wlan0", a)
        wait_address("wlan0", r"192\.168\.1\.1[0-9][0-9]/24")

    c = "192.168.1.70/24"
    c_settings = f"{c} via 192.168.1.1, DNS 192.168.1.1, DoT off"

    with subtest("netui keeps a Wi-Fi profile, and the next netui knows it"):
        machine.succeed("touch /run/allow-carol")
        netui = Netui()
        netui.save("Home on wlan0", address=c, gateway="192.168.1.1", dns="192.168.1.1", mode="Off")
        # At once, because the network is connected.
        netui.wait_screen(f"Keep {c_settings} on wlan0?")
        print(netui.screen())
        wait_address("wlan0", c)
        machine.succeed(f"test -e {wifi_profile(home)}.d/not-kept")
        netui.press("y")
        netui.wait_screen(f"{c_settings} kept on wlan0")
        machine.fail(f"test -e {wifi_profile(home)}.d/not-kept")
        netui.quit()
        assert has_address("wlan0", c) and network_file("wlan0") == wifi_profile(home)

        netui = Netui()
        netui.edit_home()
        netui.assert_shows(c, "192.168.1.1", "192.168.1.1", "Off")
        netui.press("Escape")
        leave_home()
        machine.sleep(3)
        netui.connect()
        netui.wait_screen(f"Connected to Home, {c_settings} in use on wlan0")
        wait_address("wlan0", c)

    with subtest("netui names settings made with resolvectl"):
        machine.succeed("resolvectl dns wlan0 192.0.2.99")
        machine.succeed("resolvectl dnsovertls wlan0 opportunistic")
        netui.edit_home()
        netui.press("Enter")
        netui.wait_screen("Error: Profile not in use: wlan0 has other DNS servers and the DoT mode")
        netui.wait_log("To undo that, run: resolvectl revert wlan0")
        machine.succeed("resolvectl revert wlan0")
        machine.wait_until_succeeds("resolvectl dns wlan0 | grep -q ': 192.168.1.1$'", timeout=30)
        machine.wait_until_succeeds("resolvectl dnsovertls wlan0 | grep -q ': no$'", timeout=30)
        netui.edit_home()
        netui.assert_shows(c, "192.168.1.1", "192.168.1.1", "Off")
        netui.press("Enter")
        netui.wait_screen(f"Keep {c_settings} on wlan0?")
        netui.press("y")
        netui.wait_screen(f"{c_settings} kept on wlan0")

    def lost_connections():
        return machine.succeed("journalctl -b -u hostapd-ap | grep -c AP-STA-DISCONNECTED || true").strip()

    with subtest("saved defaults remove the profile, with a password and without a new connection"):
        forget_passwords()
        agent = Agent(netui.pid)
        before = lost_connections()
        assert before != "0", "the access point does not say who leaves"
        netui.save("Home on wlan0")
        agent.answer_until(netui, "Keep the default settings on wlan0?")
        assert agent.answered >= 1
        netui.press("y")
        agent.answer_until(netui, "profile removed")
        print(netui.screen())
        print(f"{agent.answered} questions for a password")
        print(agent.screen())
        machine.fail(f"test -e {wifi_profile(home)}")
        assert network_file("wlan0").endswith("/80-wlan.network")
        wait_address("wlan0", r"192\.168\.1\.1[0-9][0-9]/24")
        wait_no_address("wlan0", c)
        assert lost_connections() == before
        netui.quit()

    with subtest("netui keeps an Ethernet profile, and the next netui removes it"):
        machine.succeed("touch /run/allow-carol")
        netui = Netui()
        netui.save("eth1", address="192.0.2.10/24", gateway="192.0.2.1", dns="9.9.9.9", mode="Strict")
        netui.wait_screen("Keep 192.0.2.10/24 via 192.0.2.1, DNS 9.9.9.9, DoT strict on eth1?")
        # There is nobody else on this network.
        netui.wait_screen("Gateway 192.0.2.1 does not answer")
        print(netui.screen())
        wait_address("eth1", "192.0.2.10/24")
        netui.press("y")
        netui.wait_log("Ethernet eth1, profile kept")
        netui.quit()
        assert network_file("eth1") == eth_profile
        machine.fail(f"test -e {eth_profile}.d/not-kept")

        netui = Netui()
        netui.edit("eth1")
        netui.assert_shows("192.0.2.10/24", "192.0.2.1", "9.9.9.9", "Strict")
        netui.fill()
        netui.press("Enter")
        netui.wait_screen("Keep the default settings on eth1?")
        netui.press("y")
        netui.wait_log("Ethernet eth1, profile removed")
        netui.quit()
        machine.fail(f"test -e {eth_profile}")
        wait_no_address("eth1", "192.0.2.10/24")
        assert network_file("eth1").endswith("/30-eth1.network")

    known = "/var/lib/iwd/Home.psk"

    def ask_for_passphrase():
        """netui, with the prompt for Home open and the passphrase typed."""
        netui = Netui()
        netui.select("Home")
        netui.connect()
        netui.wait_screen("Password for Home")
        netui.press("-l ${passphrase}")
        netui.wait_screen("Password: " + "*" * len("${passphrase}"))
        assert "${passphrase}" not in netui.screen()
        return netui

    with subtest("netui forgets a network with its profile"):
        caller = hold(home_at(a))
        caller.ok("keep")
        caller.stop()
        machine.succeed(f"test -e {known}")
        netui = Netui()
        netui.select("Home")
        netui.press_when_idle("d")
        netui.wait_screen("Forget this network?")
        netui.press("y")
        netui.wait_screen("Network Home forgotten, profile removed")
        machine.fail(f"test -e {known}")
        machine.fail(f"test -e {wifi_profile(home)}")
        netui.quit()

    with subtest("a crash of netui leaves no core dump"):
        # What is recorded if any other program of carol crashes.
        machine.succeed("runuser -u carol -- sh -c 'sleep 100 & sleep 1; kill -SEGV $!'")
        machine.wait_until_succeeds("coredumpctl list sleep", timeout=30)
        netui = ask_for_passphrase()
        # The first one only makes the runtime of Rust give up its handler. A real fault would
        # come again by itself.
        machine.succeed(f"kill -SEGV {netui.pid}")
        machine.sleep(1)
        machine.succeed(f"kill -SEGV {netui.pid}")
        netui.wait_screen("ended with 139")
        machine.sleep(5)
        print(machine.succeed("coredumpctl list; ls -l /var/lib/systemd/coredump"))
        machine.fail("coredumpctl list netui")
        machine.fail("ls /var/lib/systemd/coredump | grep netui")

    with subtest("netui joins a network with a typed passphrase"):
        netui = ask_for_passphrase()
        netui.press("Enter")
        netui.wait_screen("Connected to Home")
        wait_address("wlan0", r"192\.168\.1\.1[0-9][0-9]/24")
        machine.succeed(f"test -e {known}")

    with subtest("iwd asks again if the saved passphrase is wrong, and only iwd can ask"):
        leave_home()
        wrong = "[Security]\\nPassphrase=not-the-passphrase\\n[Settings]\\nAutoConnect=false\\n"
        machine.succeed(f"printf '{wrong}' > {known}")
        machine.sleep(3)
        netui.connect()
        netui.wait_screen("Error: ", timeout=100)
        print(netui.screen())
        netui.connect()
        netui.wait_screen("iwd asks for the password of Home")
        netui.wait_screen("Password for Home")

        network = machine.succeed(find_network(home)).strip()
        names = machine.succeed(f"busctl list --unique --no-legend | awk '$2 == {netui.pid} {{ print $1 }}'").split()
        assert names
        answers = []
        for name in names:

            def call(user, path):
                call = "net.connman.iwd.Agent.RequestPassphrase"
                _, out = machine.execute(
                    f"timeout 5 runuser -u {user} -- dbus-send --system --print-reply "
                    f"--dest={name} /org/netui/IwdPasswordAgent {call} objpath:{path} 2>&1"
                )
                print(f"{user} to {name}: {out}")
                return out

            for user in ["bob", "carol"]:
                assert "org.freedesktop.DBus.Error.AccessDenied" in call(user, network)
            # Root may ask, as iwd does, but gets nothing for another network.
            answers.append(call("root", "/another"))
        assert any("net.connman.iwd.Agent.Error.Canceled" in answer for answer in answers), answers
        netui.press("-l ${passphrase}")
        netui.press("Enter")
        netui.wait_screen("Connected to Home")
        wait_address("wlan0", r"192\.168\.1\.1[0-9][0-9]/24")
        netui.quit()
        machine.fail("journalctl -b -o cat | grep -F ${passphrase}")

    with subtest("netui finds iwd when it starts late, and does not start it"):
        machine.succeed("systemctl stop iwd")
        # Only netui connects.
        machine.succeed(f"install -m 0600 ${knownNetwork} {known}")
        netui = Netui(shows="eth1")
        machine.sleep(10)
        print(netui.screen())
        assert "Home" not in netui.screen()
        assert machine.succeed("systemctl show -P ActiveState iwd").strip() == "inactive"
        machine.succeed("systemctl start iwd")

        def join():
            netui.wait_screen("Home")
            netui.select("Home")
            netui.connect()
            netui.wait_screen("Connected to Home")
            wait_address("wlan0", r"192\.168\.1\.1[0-9][0-9]/24")

        join()
        # Where networkd lists it.
        netui.wait_screen("[Wi-Fi]  wlan0")
        machine.succeed("systemctl stop iwd")
        netui.wait_screen("Error: iwd is not running")
        # The error and the empty list come together.
        screen = netui.screen()
        assert "[Wi-Fi]" not in netui.connections(screen), screen
        # iwd removes wlan0 when it stops, but netui hears that from networkd, before or after the
        # error. Without the signal, it would only notice after up to 30 seconds.
        netui.wait_not_on_screen("[Wi-Fi]  wlan0", timeout=10)
        machine.succeed("systemctl start iwd")
        join()
        netui.quit()
        machine.succeed("rm /run/allow-carol")
        # As it was, for what follows.
        caller = hold(home_at(a))
        caller.ok("keep")
        caller.stop()
        wait_address("wlan0", a)

    with subtest("profiles are gone after a reboot"):
        caller = hold()
        caller.ok("keep")
        caller.ok(apply("wlan0", hostile, "192.168.2.50/24", "192.168.2.1"))
        caller.ok("keep")
        print(machine.succeed(f"ls -lA {d}"))
        machine.succeed(f"test -e {eth_profile} -a -e {wifi_profile(home)} -a -e {wifi_profile(hostile)}")
        check_logs()

        machine.shutdown()
        machine.start()
        boot()
        no_profiles()
        assert show("ActiveState") == "inactive"
        connect(home)
        wait_address("wlan0", r"192\.168\.1\.1[0-9][0-9]/24")
        assert not has_address("wlan0", a)
        assert network_file("wlan0").endswith("/80-wlan.network")
        assert network_file("eth1").endswith("/30-eth1.network")
        assert not has_address("eth1", "192.0.2.10/24")

    def sent_plain(name):
        """Looks up a new name, and returns whether the server got the query without TLS."""
        status, out = machine.execute(f"timeout 30 resolvectl query --cache=no {name}.example 2>&1")
        print(out)
        machine.sleep(2)
        status, _ = machine.execute(f"journalctl -b -u dnsmasq-ap | grep -F ' {name}.example from '")
        print(f"{name}: {'sent in plain text' if status == 0 else 'not sent in plain text'}")
        return status == 0

    with subtest("an undo while networkd is stopped"):
        dns = "192.168.1.1"
        strict = apply("wlan0", home, dns=dns, mode=2)
        off = apply("wlan0", home, dns=dns, mode=1)
        caller = hold(strict)
        caller.ok("keep")
        machine.wait_until_succeeds("resolvectl dnsovertls wlan0 | grep -q ': yes$'", timeout=30)
        assert not sent_plain("strict-before")

        # With networkd running, the way back ends with no plain queries.
        caller.ok(off)
        assert sent_plain("off-first"), "the log of the server shows no plain queries"
        caller.ok("revert")
        assert not sent_plain("after-revert")

        caller.ok(off)
        assert sent_plain("off-second")
        machine.succeed("systemctl stop 'systemd-networkd*.socket' systemd-networkd.service")
        caller.ok("revert")
        machine.succeed("test $(systemctl is-active systemd-networkd) = inactive")
        machine.fail(f"test -e {wifi_profile(home)}.d/not-kept")
        machine.fail(f"test -e {wifi_profile(home)}.d.swap")
        machine.succeed(f"grep -qx DNSOverTLS=yes {wifi_profile(home)}.d/99-netui.conf")
        # Only for the record: networkd cannot tell resolved about the files now.
        print(machine.succeed("resolvectl status wlan0"))
        sent_plain("while-stopped")

        machine.succeed("systemctl start systemd-networkd.socket systemd-networkd.service")
        machine.wait_until_succeeds("resolvectl dnsovertls wlan0 | grep -q ': yes$'", timeout=60)
        machine.wait_until_succeeds(f"resolvectl dns wlan0 | grep -q ': {dns}$'", timeout=60)
        assert network_file("wlan0") == wifi_profile(home)
        leaked = [name for name in ["restarted-1", "restarted-2", "restarted-3"] if sent_plain(name)]
        assert not leaked, f"Strict DoT is back, but these were sent in plain text: {leaked}"
        caller.ok(f"remove wlan0 {home}")
        caller.stop()

    with subtest("a call that arrives as the helper ends"):
        machine.succeed(f"systemctl stop {helper}")
        machine.succeed(
            "systemd-run --unit=bus-monitor dbus-monitor --system "
            "\"interface='dev.valentinus.netui1'\" \"member='ReleaseName'\" \"member='RequestName'\" "
            "\"type='signal',member='NameOwnerChanged',arg0='dev.valentinus.netui1'\""
        )
        address = "192.0.2.10/24"
        problems = []

        def given_to_networkd():
            count = "journalctl -b -u systemd-networkd -o cat | grep -c 'Reconfiguring with /run/systemd/network/00-netui' || true"
            return int(machine.succeed(count))

        def result(label, caller, number, before):
            """The answer, how often networkd was given the profile, and whether it is there."""
            answer = caller.answer(number, timeout=120)
            # Long enough for a helper that would undo it again.
            machine.sleep(10)
            exists, _ = machine.execute(f"test -e {eth_profile}")
            there = exists == 0 or has_address("eth1", address)
            uses = given_to_networkd() - before
            found = f"{label}: answer {answer!r}, networkd was given the profile {uses} times, it is {'there' if there else 'not there'}"
            print(found)
            return answer, uses, there, found

        def carried_out(label, caller, number, before):
            answer, _, there, found = result(label, caller, number, before)
            keep = caller.answer(caller.send("keep"))
            if answer != "ok" or not there or keep != "ok":
                problems.append(f"{found}, Keep: {keep}")
            caller.answer(caller.send("remove eth1 -"))

        def refused(label, caller, number, before):
            """The helper says that it is stopping and does nothing, and the next one does it."""
            answer, uses, there, found = result(label, caller, number, before)
            state, ended = show("ActiveState"), show("Result")
            if stopping not in answer or uses or there or state != "inactive" or ended != "success":
                problems.append(f"{found}, the helper is {state}: {ended}")
            carried_out(f"{label}, second try", caller, caller.send(eth), given_to_networkd())

        def new_caller():
            """With a helper that is running and has nothing to do."""
            caller = Caller("alice")
            caller.fails("revert", "no change of yours")
            return caller, show("MainPID"), given_to_networkd()

        for attempt in range(1, 4):
            # Just before the helper gives up its name. It is stopped while its idle time
            # ends, so the call is already waiting when it goes on.
            caller, pid, before = new_caller()
            machine.sleep(56)
            assert show("ActiveState") == "active"
            machine.succeed(f"kill -STOP {pid}")
            number = caller.send(eth)
            machine.sleep(8)
            machine.succeed(f"kill -CONT {pid}")
            refused(f"just before the name is released, attempt {attempt}", caller, number, before)
            caller.stop()
            machine.succeed(f"systemctl stop {helper}")

        for attempt in range(1, 4):
            # The call and SIGTERM are both there when the helper goes on. systemd sends
            # SIGCONT right after SIGTERM.
            caller, pid, before = new_caller()
            machine.succeed(f"kill -STOP {pid}")
            number = caller.send(eth)
            machine.sleep(2)
            machine.succeed(f"systemctl stop {helper}")
            refused(f"together with SIGTERM, attempt {attempt}", caller, number, before)
            caller.stop()
            machine.succeed(f"systemctl stop {helper}")

        for attempt in range(1, 4):
            # The moment the helper has given up its name, while it is still running.
            caller, _, before = new_caller()
            number = caller.send("apply-on-exit " + eth.removeprefix("apply "))
            carried_out(f"as the name is released, attempt {attempt}", caller, number, before)
            caller.stop()
            machine.succeed(f"systemctl stop {helper}")

        print(machine.succeed("journalctl -b -u bus-monitor -o cat --no-pager"))
        check_logs()
        assert not problems, "\n".join(problems)
  '';
}
