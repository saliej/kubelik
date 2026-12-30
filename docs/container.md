# kubelik in a container

A release has container images with `kbk`, for Docker or Podman. They are useful to try kubelik, or to test in a
CI job, because removing the container removes everything. For permanent use,
[install](installation.md) kubelik on the machine.

```sh
docker load --input kbk-VERSION-image-linux-amd64.tar
docker run --detach --name kubelik --privileged --stop-timeout 120 --restart unless-stopped \
    --publish 127.0.0.1:6443:6443 --volume kubelik:/var/lib/kubelik kubelik:VERSION
docker cp kubelik:/var/lib/kubelik/admin.kubeconfig .
kubectl --kubeconfig admin.kubeconfig get nodes
```

`--privileged` is necessary, because containers of Pods run inside of this container. **Programs in it can
control the whole machine**, so only run what you trust. The [rootless installation](installation.md) needs no
such rights.

- The volume keeps all data. Without it, everything is gone with the container.
- For Ingresses, also publish the ports 80 and 443, and for other Services with the type `LoadBalancer` or
  `NodePort` theirs.
- `docker stop` ends Pods in order, for which 10 seconds, the default of Docker, can be too short.
- Set the [configuration](configuration.md) with variables, for example `--env KBK_ADDON_INGRESS=false`.
- Run other commands inside: `docker exec kubelik kbk status`.
- To update, load the new image, and create the container again with the same volume. `kbk upgrade` would
  only change this container. There is no automatic way back, so make a
  [backup](operations.md#backup-and-restore) before.

If another port than 6443 is published, change the address in the kubeconfig.
