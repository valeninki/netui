"""A caller of netui-helper for the VM test, on a bus connection of its own.

Usage: client.py NAME

Reads one command per line from the FIFO /tmp/NAME/in and appends to /tmp/NAME/out. Every
call gets a line when it is sent and one with its answer:

    3 sent
    3 ok
    3 error org.freedesktop.DBus.Error.AccessDenied Not authorized: ...

The commands, where "-" stands for a setting that is not there:

    apply INTERFACE SSID_HEX ADDRESS/PREFIX GATEWAY DNS,DNS MODE
    remove INTERFACE SSID_HEX
    keep
    revert
    apply-on-exit ...   like apply, but sent when the helper gives up its name
    agent               runs pkttyagent, which asks for passwords on the terminal
"""

import os
import signal
import subprocess
import sys
import threading

from jeepney import DBusAddress, HeaderFields, MessageFlag, MessageType, new_method_call
from jeepney.bus_messages import MatchRule, message_bus
from jeepney.io.threading import Proxy, open_dbus_router

NAME = "dev.valentinus.netui1"
HELPER = DBusAddress("/dev/valentinus/netui1", bus_name=NAME, interface=NAME)

# Ctrl-C on the terminal is for pkttyagent only. A handler, unlike SIG_IGN, is not inherited.
signal.signal(signal.SIGINT, lambda *_: None)

# Not right in /tmp: there, root cannot write to a FIFO of another user.
path = "/tmp/" + sys.argv[1]
os.mkdir(path)
os.mkfifo(path + "/in")
# Also for writing, so that reading never reaches the end.
commands = os.fdopen(os.open(path + "/in", os.O_RDWR))
results = open(path + "/out", "a", buffering=1)
lock = threading.Lock()


def report(*words):
    with lock:
        print(*words, file=results)


def ip(text):
    return b"" if text == "-" else bytes(int(part) for part in text.split("."))


def ssid(text):
    return b"" if text == "-" else bytes.fromhex(text)


def message(command, args):
    if command == "apply":
        interface, name, address, gateway, dns, mode = args
        address, _, prefix = address.partition("/")
        servers = [] if dns == "-" else [ip(server) for server in dns.split(",")]
        body = (interface, ssid(name), ip(address), ip(gateway), int(prefix or 0), servers, int(mode))
        call = new_method_call(HELPER, "Apply", "sayayayyaayy", body)
    elif command == "remove":
        call = new_method_call(HELPER, "Remove", "say", (args[0], ssid(args[1])))
    else:
        call = new_method_call(HELPER, command.capitalize())
    call.header.flags |= MessageFlag.allow_interactive_authorization
    return call


def send(router, number, call):
    report(number, "sent")
    reply = router.send_and_get_reply(call, timeout=300)
    if reply.header.message_type == MessageType.error:
        error = reply.header.fields[HeaderFields.error_name]
        report(number, "error", error, *reply.body)
    else:
        report(number, "ok")


def send_on_exit(router, number, call):
    rule = MatchRule(type="signal", sender=message_bus.bus_name, member="NameOwnerChanged")
    rule.add_arg_condition(0, NAME)
    with router.filter(rule) as signals:
        Proxy(message_bus, router).AddMatch(rule)
        report(number, "armed")
        # The new owner is empty when the name is given up.
        while signals.get(timeout=300).body[2]:
            pass
        send(router, number, call)


with open_dbus_router(bus="SYSTEM") as router:
    agent = None
    report("ready")
    for number, line in enumerate(commands, start=1):
        command, *args = line.split()
        if command == "agent":
            ready, registered = os.pipe()
            agent = subprocess.Popen(
                ["pkttyagent", "--process", str(os.getpid()), "--notify-fd", str(registered)],
                pass_fds=[registered],
            )
            os.close(registered)
            # pkttyagent closes its end once polkit knows it.
            os.read(ready, 1)
            report(number, "ok" if agent.poll() is None else "error agent did not start")
            continue
        target, args = send, list(args)
        if command == "apply-on-exit":
            target, command = send_on_exit, "apply"
        call = message(command, args)
        threading.Thread(target=target, args=(router, number, call), daemon=True).start()
