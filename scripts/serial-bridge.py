#!/usr/bin/env python3
"""Serve a serial port over TCP, like ser2net: for running enbygg where it cannot open the port
itself (in Docker on a Mac, say) or on another machine than the one with the Z-Wave stick.

    scripts/serial-bridge.py /dev/cu.usbmodem11101          # port 4001, 115200 baud
    scripts/serial-bridge.py /dev/ttyACM0 --port 4001 --baud 115200 --bind 0.0.0.0

Then, in enbygg's config:

    [[plugin]]
    use = "zwave"
    host = "host.docker.internal"   # or this machine's address
    port = 4001

One client at a time; a new one takes over from the old. Only the Python standard library, for
macOS and Linux. Anyone who can reach the port controls the Z-Wave network: by default it
listens on 127.0.0.1 only (Docker Desktop reaches that as host.docker.internal).
"""

import argparse
import os
import selectors
import socket
import sys
import termios
import time
import tty

SPEEDS = {9600: termios.B9600, 19200: termios.B19200, 38400: termios.B38400,
          57600: termios.B57600, 115200: termios.B115200, 230400: termios.B230400}


def open_port(path, baud):
    fd = os.open(path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    tty.setraw(fd)
    attrs = termios.tcgetattr(fd)
    attrs[2] |= termios.CLOCAL | termios.CREAD
    attrs[2] &= ~(termios.CSTOPB | termios.PARENB)
    attrs[4] = attrs[5] = SPEEDS[baud]
    attrs[6][termios.VMIN] = 0
    attrs[6][termios.VTIME] = 0
    termios.tcsetattr(fd, termios.TCSANOW, attrs)
    termios.tcflush(fd, termios.TCIOFLUSH)
    return fd


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("device")
    ap.add_argument("--port", type=int, default=4001)
    ap.add_argument("--bind", default="127.0.0.1")
    ap.add_argument("--baud", type=int, default=115200, choices=sorted(SPEEDS))
    args = ap.parse_args()

    try:
        fd = open_port(args.device, args.baud)
    except (OSError, termios.error) as e:
        sys.exit(f"cannot open {args.device}: {e}")
    server = socket.create_server((args.bind, args.port), reuse_port=False)
    server.setblocking(False)
    print(f"{args.device} at {args.baud} baud on {args.bind}:{args.port}", flush=True)

    sel = selectors.DefaultSelector()
    sel.register(server, selectors.EVENT_READ, "accept")
    sel.register(fd, selectors.EVENT_READ, "serial")
    client = None
    while True:
        for key, _ in sel.select():
            if key.data == "accept":
                conn, addr = server.accept()
                if client is not None:
                    print("a new client takes over", flush=True)
                    sel.unregister(client)
                    client.close()
                conn.setblocking(True)
                conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                client = conn
                sel.register(client, selectors.EVENT_READ, "client")
                print(f"client {addr[0]}:{addr[1]}", flush=True)
            elif key.data == "serial":
                try:
                    data = os.read(fd, 4096)
                except BlockingIOError:
                    continue
                except OSError as e:
                    sys.exit(f"lost {args.device}: {e}")
                if not data:
                    sys.exit(f"lost {args.device}")
                if client is not None:
                    try:
                        client.sendall(data)
                    except OSError:
                        pass
            else:
                try:
                    data = client.recv(4096)
                except OSError:
                    data = b""
                if not data:
                    print("client left", flush=True)
                    sel.unregister(client)
                    client.close()
                    client = None
                    continue
                view = memoryview(data)
                while view:
                    try:
                        view = view[os.write(fd, view):]
                    except BlockingIOError:
                        time.sleep(0.01)


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        pass
