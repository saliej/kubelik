#!/usr/bin/env python3
"""Create ConfigMaps as fast as possible while the server fails, and check later that none is lost.

Usage: writer.py write DATA_DIR SERVER LOG    until it gets SIGTERM
       writer.py check DATA_DIR SERVER LOG

LOG has the names that the server confirmed. It is on the disk before the next request.
"""

import os
import signal
import sys
import time

from benchmark import Client

MAPS = "/api/v1/namespaces/default/configmaps"


def write(client, log):
    stopped = []
    signal.signal(signal.SIGTERM, lambda *_: stopped.append(True))
    # A power failure can cut the last line. The server confirmed it, but nobody knows its name.
    if os.path.exists(log):
        with open(log, "rb+") as previous:
            previous.truncate(previous.read().rfind(b"\n") + 1)
    with open(log, "a", encoding="ascii") as output:
        while not stopped:
            name = f"write-{os.getpid()}-{time.time_ns()}"
            try:
                client.send("POST", MAPS, {"metadata": {"name": name}, "data": {"name": name}})
            except (OSError, RuntimeError, ValueError, client.failure):
                # Nobody knows whether this one exists.
                client.connection.close()
                client.connection = client.connect()
                time.sleep(0.05)
                continue
            output.write(name + "\n")
            output.flush()
            os.fsync(output.fileno())


def check(client, log):
    with open(log, encoding="ascii") as names:
        # A power failure can cut the last line.
        confirmed = {line.strip() for line in names if line.endswith("\n")}
    found = {}
    items, _ = client.send("GET", MAPS)
    for item in items["items"]:
        found[item["metadata"]["name"]] = item.get("data", {}).get("name")
    lost = [name for name in confirmed if found.get(name) != name]
    print(f"{len(confirmed)} confirmed, {len(found)} found, {len(lost)} lost {lost[:3]}")
    return 1 if lost or len(confirmed) < 20 else 0


if __name__ == "__main__":
    command, data_dir, server, path = sys.argv[1:]
    if command == "write":
        write(Client(data_dir, server), path)
    else:
        sys.exit(check(Client(data_dir, server), path))
