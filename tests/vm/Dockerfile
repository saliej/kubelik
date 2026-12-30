# QEMU environment for hosts without QEMU installed.
FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends genisoimage qemu-system-x86 qemu-utils seabios \
    && rm -rf /var/lib/apt/lists/*
