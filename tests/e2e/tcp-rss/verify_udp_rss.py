#!/usr/bin/env python3
"""Independently verify actual RX queues from the isolated udp_rss_client."""

import argparse
import ast
import ipaddress
import re
from pathlib import Path

from verify_tcp_rss import toeplitz


def verify(path, peer, fault):
    text = path.read_text()
    snapshot = re.search(r"^RSS key=([0-9a-f]+) flags=(\d+) reta=(\[.*\])$", text, re.M)
    assert snapshot, "Missing effective UDP RSS snapshot"
    key = bytes.fromhex(snapshot[1])
    reta = ast.literal_eval(snapshot[3])
    assert len(key) == 40 and reta and len(reta) & (len(reta) - 1) == 0
    assert set(reta) == {0, 1}, "Both queues must be represented"
    assert int(snapshot[2]) & 32, "IPv4 UDP full-tuple RSS must be enabled"
    observed = [set(), set()]
    traffic = {}
    payload = [0, 0]
    packets = [0, 0]
    for line in text.splitlines():
        if "UDP wire ingress" not in line:
            continue
        fields = dict(re.findall(r"(\w+)=([^\s]+)", line))
        if fields["source"] != peer or fields["destination"] != "10.0.1.4":
            continue
        assert int(fields["source_port"]) == 9000
        queue = int(fields["queue"])
        assert queue in (0, 1)
        data = ipaddress.IPv4Address(peer).packed
        data += ipaddress.IPv4Address("10.0.1.4").packed
        data += (9000).to_bytes(2, "big")
        port = int(fields["destination_port"])
        data += port.to_bytes(2, "big")
        assert queue == reta[toeplitz(key, data) & (len(reta) - 1)], f"Wrong UDP RX queue: {line}"
        observed[queue].add(port)
        size, count = traffic.get((queue, port), (0, 0))
        traffic[(queue, port)] = (size + int(fields["payload"]), count + 1)
        payload[queue] += int(fields["payload"])
        packets[queue] += 1
    if fault:
        assert "UDP RSS changed rejected before datagram" in text
        assert "UDP RSS readback-change admission gate passed" in text
        assert all(count >= 1472 for count in payload), "Fault must follow traffic on both queues"
    else:
        assert "UDP RSS qualification passed: workers=2 clients=8" in text
        reports = [set(), set()]
        for queue, port, size, count in re.findall(
            r"^UDP client queue=(\d+) port=(\d+) bytes=(\d+) datagrams=(\d+)$", text, re.M
        ):
            assert int(size) == 1049544 and int(count) == 716
            assert traffic[(int(queue), int(port))] == (int(size), int(count))
            reports[int(queue)].add(int(port))
        assert all(len(ports) == 4 for ports in reports), reports
        assert reports[0].isdisjoint(reports[1])
        assert reports == observed, (reports, observed)
        assert all(count >= 4 * 1024 * 1024 for count in payload), payload
    print(f"Verified native UDP RSS: packets={packets} payload={payload} ports={observed}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("--peer", default="10.0.1.6")
    parser.add_argument("--fault", action="store_true")
    args = parser.parse_args()
    verify(args.log, args.peer, args.fault)
