# ADR 0029: Ingress

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Users expect that an Ingress works without the installation of a controller. The plan names Traefik as
the default.

## Decision

- **API.** Ingress, IngressClass, ServiceCIDR, and IPAddress are available with the rules of upstream.
  A new Ingress without a class gets the default one. If there are several default classes, the newest
  one wins.
- **Networks of Services** cannot be added. The object `kubernetes` of the type ServiceCIDR shows the
  only one. IPAddress objects can be stored, but kubelik does not create them for its Services.
- **Traefik** is the add-on `ingress` (ADR 0028), with the setting `addons.ingress`. It reads Ingress
  objects, and needs no types of its own. It runs without privileges and with a read-only file system.
- **Ports.** Its Service has the type LoadBalancer with the ports 80 and 443. In rootless mode these
  are 10080 and 10443 of the host, like for all Services (ADR 0027).
- **The class** `traefik` is the default. Users who install another controller can disable the add-on,
  or only remove the annotation that makes the class the default.
- **TLS** uses the Secrets that an Ingress names. For other names, Traefik has a certificate that it
  signs itself.
- **Privacy.** Traefik does not look for updates, and sends no usage data.

## Consequences

- Traefik can read all Secrets, because an Ingress can name any Secret of its namespace.
- The download is 65 MB, and Traefik uses about 126 MB of memory. Small machines can disable it.
- The address of the client reaches the application in `X-Forwarded-For`. In rootless mode,
  connections from the machine itself have the address 10.41.0.2.
- The types of Traefik (`IngressRoute`, `Middleware`) are not available before kubelik supports
  CustomResourceDefinitions.

## Alternatives considered

- **ingress-nginx.** Upstream has retired it.
- **An ingress controller in the agent.** Would use less memory, but TLS, HTTP/2, and WebSockets need
  much code that is exposed to the network.
- **Gateway API.** Out of scope for v1.
