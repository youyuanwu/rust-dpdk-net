#!/usr/bin/env python3
"""Linux echo peer for isolated TCP RSS qualification."""

import argparse
import socket
import socketserver
import threading


class Echo(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.settimeout(30)
        self.request.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        total = 0
        try:
            while data := self.request.recv(65536):
                self.request.sendall(data)
                total += len(data)
        except ConnectionResetError:
            print(f"Peer reset: {self.client_address}", flush=True)
        finally:
            print(f"Echoed {total} bytes for {self.client_address}", flush=True)


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("addresses", nargs="+")
    args = parser.parse_args()
    servers = [Server((address, 8080), Echo) for address in args.addresses]
    for server in servers[1:]:
        threading.Thread(target=server.serve_forever, daemon=True).start()
    print(f"Echo peer ready: {args.addresses}", flush=True)
    try:
        servers[0].serve_forever()
    finally:
        for server in servers:
            server.server_close()
