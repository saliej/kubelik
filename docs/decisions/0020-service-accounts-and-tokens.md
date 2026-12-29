# ADR 0020: ServiceAccounts and their tokens

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Programs in Pods need an identity for the API. In Kubernetes this is a ServiceAccount, and tokens
prove it. What an identity may do is the subject of RBAC, which is a separate decision.

## Decision

- **Tokens** are JSON Web Tokens with the claims of upstream, signed with ES256. The key is created
  at the first start and stored in `pki/service-account.key`. A token must name this key and this
  algorithm, so that its header cannot choose how it is checked.
- **Validity.** A correct signature is not enough. With every request, the API checks that the
  ServiceAccount still exists with the same UID, and also the Pod, Secret, or node that the token
  is bound to. Tokens of a Pod stay valid for 60 seconds after its end.
- **Pods** get the ServiceAccount `default` unless they name another one, together with its image
  pull secrets. A volume with a token, the certificate authority, and the namespace appears in
  every container, unless the Pod or the ServiceAccount turns this off.
- **The agent** issues the tokens in volumes itself, because it runs in the same process. It
  replaces them after 80 percent of their time. It looks once per minute, and tokens are valid for
  at least 10 minutes.
- **A controller** creates the ServiceAccount `default` and the ConfigMap `kube-root-ca.crt` in every
  namespace. If a Pod is faster, the API creates the ServiceAccount.
- **Tokens without an end** exist only in Secrets of the type `kubernetes.io/service-account-token`.
  Such a Secret is deleted together with its ServiceAccount.
- **Requests.** A client certificate takes precedence over a token. An invalid token is refused even
  for public paths, so that the mistake is visible.
- **Reviews.** `TokenReview`, `SelfSubjectReview` (`kubectl auth whoami`), and `TokenRequest`
  (`kubectl create token`) are answered without storing anything. kubectl sends the last one as
  Protobuf, which is why the API decodes this format for these three types.

## Differences from upstream

- The issuer has no discovery document, so that other systems can check tokens only with
  `TokenReview`.
- Replacing the key makes all tokens invalid. Those in volumes and Secrets are issued again.
- Files with tokens can be read by every user in the container.

## Not possible yet

- Until RBAC exists, a token only gives access to discovery.
- The Service `kubernetes` and its environment variables do not exist before Phase 3, so that
  client libraries in Pods do not find the API server.
