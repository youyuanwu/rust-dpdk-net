#!/usr/bin/env python3
"""Verify native RX queue evidence from the isolated tcp_rss_client example."""

import argparse
import ast
import ipaddress
import re
from pathlib import Path


def toeplitz(key, data):
    result = 0
    for bit in range(len(data) * 8):
        if data[bit // 8] & (0x80 >> (bit % 8)):
            window = 0
            for offset in range(32):
                index = bit + offset
                window = (window << 1) | ((key[index // 8] >> (7 - index % 8)) & 1)
            result ^= window
    return result


def verify(path, peer, fault):
    text = path.read_text()
    match = re.search(r"^RSS key=([0-9a-f]+) flags=(\d+) reta=(\[.*\])$", text, re.M)
    assert match, "Missing effective RSS snapshot"
    key = bytes.fromhex(match[1])
    reta = ast.literal_eval(match[3])
    assert len(key) == 40 and reta and len(reta) & (len(reta) - 1) == 0
    assert set(reta) == {0, 1}, "Both queues must be represented"
    syns = [set(), set()]
    fins = [set(), set()]
    payload = [0, 0]
    packets = [0, 0]
    for line in text.splitlines():
        if "TCP wire ingress" not in line:
            continue
        fields = dict(re.findall(r"(\w+)=([^\s]+)", line))
        if fields["source"] != peer or fields["destination"] != "10.0.1.4":
            continue
        queue = int(fields["queue"])
        assert queue in (0, 1)
        data = ipaddress.IPv4Address(fields["source"]).packed
        data += ipaddress.IPv4Address(fields["destination"]).packed
        data += int(fields["source_port"]).to_bytes(2, "big")
        data += int(fields["destination_port"]).to_bytes(2, "big")
        if not fault:
            expected = reta[toeplitz(key, data) & (len(reta) - 1)]
            assert queue == expected, f"Wrong RX queue: {line}"
        port = int(fields["destination_port"])
        if fields["syn"] == "true" and fields["ack"] == "true":
            syns[queue].add(port)
        if fields["fin"] == "true":
            fins[queue].add(port)
        payload[queue] += int(fields["payload"])
        packets[queue] += 1
    if fault:
        assert "RSS changed rejected before SYN: RssChanged" in text
        assert "RSS readback-change admission gate passed" in text
        assert all(payload), "Fault must follow actual traffic on both workers"
    else:
        assert "RSS active-open qualification passed:" in text
        assert all(len(ports) == 4 for ports in syns), syns
        assert syns[0].isdisjoint(syns[1]), "Conflicting live source ports"
        assert all(syns[queue] <= fins[queue] for queue in (0, 1)), fins
        assert all(count >= 4 * 1024 * 1024 for count in payload), payload
    print(f"Verified native RSS: packets={packets} payload={payload} SYN-ACK ports={syns}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("--peer", default="10.0.1.6")
    parser.add_argument("--fault", action="store_true")
    args = parser.parse_args()
    verify(args.log, args.peer, args.fault)
