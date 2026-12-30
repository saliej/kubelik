#!/usr/bin/env python3
"""Measure how fast a server is, and compare it with the targets of docs/implementation-plan.md.

Usage: benchmark.py DATA_DIR SERVER [--pods NUMBER] [--image IMAGE]

DATA_DIR is the data directory of the server, and SERVER its address, for example 127.0.0.1:6443. The
objects are in the namespace `benchmark`, which is deleted at the end. The exit code is 1 if a target
is missed.
"""

import argparse
import http.client
import json
import ssl
import sys
import threading
import time
from pathlib import Path

NAMESPACE = "benchmark"
OBJECTS = 1000
SERVICES = 50
READS = 4000
CLIENTS = 4
CHANGES = 200
# Pods that start one after another.
STARTS = 20
# How long the reads are measured while many Pods start, in seconds.
BURST = 12

failures = []


class Client:
    """One connection to the API."""

    failure = http.client.HTTPException

    def __init__(self, data_dir, server):
        pki = Path(data_dir) / "pki"
        self.context = ssl.create_default_context(cafile=pki / "ca.crt")
        self.context.load_cert_chain(pki / "admin.crt", pki / "admin.key")
        self.server = server
        self.connection = self.connect()

    def connect(self):
        return http.client.HTTPSConnection(self.server, context=self.context, timeout=120)

    def send(self, method, path, body=None, kind="application/json"):
        """Send a request. Returns the answer and how long it took in milliseconds."""
        data = None if body is None else json.dumps(body)
        start = time.perf_counter()
        self.connection.request(method, path, data, {"Content-Type": kind})
        response = self.connection.getresponse()
        answer = response.read()
        duration = (time.perf_counter() - start) * 1000
        if response.status >= 300 and not (method == "DELETE" and response.status == 404):
            raise RuntimeError(f"{method} {path}: {response.status} {answer[:300]}")
        return json.loads(answer), duration


class Watch(threading.Thread):
    """Remembers when an event for which `key` returns something arrived first."""

    def __init__(self, client, path, key):
        super().__init__(daemon=True)
        client.connection.request("GET", f"{path}?watch=true&timeoutSeconds=1800")
        self.response = client.connection.getresponse()
        self.key = key
        self.times = {}
        self.changed = threading.Condition()
        self.start()

    def run(self):
        for line in self.response:
            now = time.perf_counter()
            key = self.key(json.loads(line))
            if key is not None:
                with self.changed:
                    self.times.setdefault(key, now)
                    self.changed.notify_all()

    def wait(self, keys, timeout):
        """When all these events were there, in the same order."""
        with self.changed:
            done = self.changed.wait_for(lambda: all(key in self.times for key in keys), timeout)
            if not done:
                missing = [key for key in keys if key not in self.times]
                raise RuntimeError(f"no event for {len(missing)} objects, such as {missing[0]}")
            return [self.times[key] for key in keys]


def percentile(values, wanted):
    values = sorted(values)
    return values[min(len(values) - 1, int(len(values) * wanted / 100))]


def report(name, values, unit="ms", **targets):
    """Print the median and the slowest values. `targets` has limits such as p99=20."""
    numbers = {f"p{wanted}": percentile(values, wanted) for wanted in (50, 95, 99)}
    text = "  ".join(f"{key} {value:9.1f}" for key, value in numbers.items())
    print(f"{name:<44} {text} {unit}  ({len(values)})", flush=True)
    for key, limit in targets.items():
        if numbers[key] > limit:
            failures.append(f"{name}: {key} is {numbers[key]:.1f} {unit}, the target is {limit}")


def parallel(clients, jobs):
    """Do all jobs, which get a client. Returns the results."""
    jobs = iter(jobs)
    lock = threading.Lock()
    results, errors = [], []

    def work(client):
        try:
            while not errors:
                with lock:
                    job = next(jobs, None)
                if job is None:
                    return
                result = job(client)
                with lock:
                    results.append(result)
        except Exception as error:  # The main thread reports it.
            errors.append(error)

    threads = [threading.Thread(target=work, args=[client]) for client in clients]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    if errors:
        raise errors[0]
    return results


def pod_spec(image):
    return {
        "terminationGracePeriodSeconds": 0,
        "containers": [{
            "name": "main",
            "image": image,
            "imagePullPolicy": "IfNotPresent",
            "command": ["sleep", "100000"],
            "resources": {"requests": {"cpu": "1m", "memory": "1Mi"}},
        }],
    }


def is_ready(event):
    """The name of a Pod that is ready."""
    pod = event["object"]
    conditions = pod.get("status", {}).get("conditions") or []
    ready = any(entry["type"] == "Ready" and entry["status"] == "True" for entry in conditions)
    return pod["metadata"]["name"] if ready else None


MAPS = f"/api/v1/namespaces/{NAMESPACE}/configmaps"


def get(index):
    return lambda client: client.send("GET", f"{MAPS}/map-{index % OBJECTS}")[1]


def get_page(_):
    return lambda client: client.send("GET", f"{MAPS}?limit=100")[1]


def measure_reads(clients, title):
    report(f"get an object{title}", parallel(clients, map(get, range(READS))), p99=20)
    pages = parallel(clients, map(get_page, range(READS // 10)))
    report(f"list 100 objects{title}", pages, p99=100)


def measure_burst(clients, title):
    """Measure for a fixed time, so that a faster server does not measure another part of the burst.

    The new Pods keep all processors busy. No target applies to that, so this only reports.
    """
    objects, pages = [], []
    end = time.perf_counter() + BURST
    while time.perf_counter() < end:
        objects += parallel(clients, map(get, range(100)))
        pages += parallel(clients, map(get_page, range(10)))
    report(f"get an object{title}", objects)
    report(f"list 100 objects{title}", pages)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("data_dir")
    parser.add_argument("server")
    parser.add_argument("--pods", type=int, default=100)
    parser.add_argument("--image", default="registry.k8s.io/e2e-test-images/busybox:1.36.1-1")
    options = parser.parse_args()
    new_client = lambda: Client(options.data_dir, options.server)
    clients = [new_client() for _ in range(CLIENTS)]
    client = clients[0]
    space = f"/api/v1/namespaces/{NAMESPACE}"
    client.send("POST", "/api/v1/namespaces", {"metadata": {"name": NAMESPACE}})
    try:
        run(options, new_client, clients, space)
    finally:
        start = time.perf_counter()
        client.connection = client.connect()
        client.send("DELETE", space)
        deleted = f"/api/v1/namespaces?fieldSelector=metadata.name%3D{NAMESPACE}"
        while client.send("GET", deleted)[0]["items"]:
            time.sleep(0.1)
        print(f"{'delete everything':<44} {time.perf_counter() - start:.1f} s")
    for failure in failures:
        print(f"MISSED: {failure}")
    return 1 if failures else 0


def run(options, new_client, clients, space):
    client = clients[0]

    def create_map(index):
        document = {"metadata": {"name": f"map-{index}"}, "data": {"text": "a" * 1024}}
        return lambda client: client.send("POST", MAPS, document)[1]

    report("create an object", parallel(clients, map(create_map, range(OBJECTS))))
    measure_reads(clients, "")

    revision = lambda event: event["object"].get("data", {}).get("change")
    watch = Watch(new_client(), MAPS, revision)
    kind = "application/merge-patch+json"
    durations, starts = [], []
    for index in range(CHANGES):
        starts.append(time.perf_counter())
        patch = {"data": {"change": str(index)}}
        durations.append(client.send("PATCH", f"{MAPS}/map-{index}", patch, kind)[1])
    ends = watch.wait([str(index) for index in range(CHANGES)], 60)
    report("change an object", durations)
    delays = [(end - start) * 1000 for start, end in zip(starts, ends)]
    report("from a change to the event for others", delays, p99=1000)

    pods = f"{space}/pods"
    ready = Watch(new_client(), pods, is_ready)
    durations = []
    # The first one can be slower, because the image has to be unpacked.
    for index in range(STARTS + 1):
        name = f"single-{index}"
        start = time.perf_counter()
        client.send("POST", pods, {"metadata": {"name": name}, "spec": pod_spec(options.image)})
        durations.append(ready.wait([name], 120)[0] - start)
    report("start a pod", durations[1:], "s", p50=2, p95=5)
    for index in range(STARTS + 1):
        client.send("DELETE", f"{pods}/single-{index}")

    for index in range(SERVICES):
        spec = {"selector": {"app": f"web-{index % 10}"}, "ports": [{"port": 80}]}
        client.send("POST", f"{space}/services", {"metadata": {"name": f"web-{index}"}, "spec": spec})
    start = time.perf_counter()
    for index in range(10):
        labels = {"app": f"web-{index}"}
        replicas = options.pods // 10
        client.send("POST", f"/apis/apps/v1/namespaces/{NAMESPACE}/deployments", {
            "metadata": {"name": f"web-{index}"},
            "spec": {
                "replicas": replicas,
                "selector": {"matchLabels": labels},
                "template": {"metadata": {"labels": labels}, "spec": pod_spec(options.image)},
            },
        })
    measure_burst(clients, ", while pods start")
    wanted = options.pods // 10 * 10
    while True:
        items = client.send("GET", pods)[0]["items"]
        ready_pods = [pod for pod in items if is_ready({"object": pod})]
        if len(ready_pods) == wanted:
            break
        if time.perf_counter() - start > 600:
            raise RuntimeError(f"only {len(ready_pods)} of {wanted} pods are ready")
        time.sleep(0.2)
    print(f"{f'start {wanted} pods':<44} {time.perf_counter() - start:.1f} s", flush=True)
    measure_reads(clients, f", with {wanted} pods")


if __name__ == "__main__":
    sys.exit(main())
