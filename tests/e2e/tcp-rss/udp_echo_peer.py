#!/usr/bin/env python3
"""Linux UDP echo peer for the isolated UDP RSS client (port 9000)."""

import argparse
import selectors
import socket


def run(addresses):
    with selectors.DefaultSelector() as selector:
        sockets = []
        try:
            for address in addresses:
                peer = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
                sockets.append(peer)
                peer.bind((address, 9000))
                selector.register(peer, selectors.EVENT_READ)
            print(f"UDP echo ready: {addresses}", flush=True)
            while True:
                for key, _ in selector.select():
                    data, endpoint = key.fileobj.recvfrom(65535)
                    if key.fileobj.sendto(data, endpoint) != len(data):
                        raise RuntimeError("Incomplete UDP echo")
        finally:
            for peer in sockets:
                peer.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("addresses", nargs="+")
    args = parser.parse_args()
    try:
        run(args.addresses)
    except KeyboardInterrupt:
        pass
