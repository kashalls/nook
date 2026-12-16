#!/bin/bash
# Give pods volumes of the Nook host on this machine, with Kubernetes itself:
# k3s runs the given image with the given package of dist/charts/nook-csi.
# Usage: csi.sh IMAGE CHART K3S    from a checkout after tests/install-host.sh, whose
# addresses include this machine's, with a pool nookci to import.
# Needs docker, helm, zfsutils-linux and sudo.
set -Eeuo pipefail
image=$1 chart=$2 k3s=$(realpath "$3")
: "${GUID:?of the pool nookci}"
address=$(hostname -I | cut -d' ' -f1)
node=$(hostname)
nookctl=(target/debug/nookctl -e "$address:51000")
work=$(mktemp -d)
export KUBECONFIG=$work/kubeconfig
k() { "$k3s" kubectl "$@"; }
trap 'echo "FAILED at line $LINENO" >&2; (details) >&2; exit 1' ERR
trap 'sudo systemctl stop k3s-test 2>/dev/null || true; rm -rf "$work"' EXIT
details() {
  trap - ERR
  set +e
  if ! [ -s "$KUBECONFIG" ]; then return; fi
  k get pods,pvc,pv,volumeattachments -A -o wide
  k describe pods
  k describe pvc
  for c in driver provisioner attacher resizer; do
    echo "--- controller $c"
    k -n nook-csi logs deploy/nook-csi-controller -c "$c" --tail=40
  done
  for c in driver registrar; do
    echo "--- node $c"
    k -n nook-csi logs ds/nook-csi-node -c "$c" --tail=40
  done
  k -n nook-csi describe pods | tail -n 60
  sudo journalctl -n 40 --no-pager -u nook-helper -u nookd -u nook-nvme
  sudo dmesg | tail -n 30
}

host=nqn.2026-12.io.github.kashalls:nook-csi:$node
# What is in a pool can only be planned once it is imported.
cat > "$work/import.yaml" <<EOF
version: v1alpha1
storage:
  pools:
    - { name: nookci, mode: import, guid: "$GUID" }
EOF
"${nookctl[@]}" apply -f "$work/import.yaml"
cat > "$work/nook.yaml" <<EOF
version: v1alpha1
host: { hostname: $node }
storage:
  pools:
    - { name: nookci, mode: import, guid: "$GUID" }
  datasets:
    - { name: nookci/k8s, owner: { uid: 0, gid: 0, mode: "0777" } }
  provisioning:
    - { name: k8s, parent: nookci/k8s, hosts: [ "$host" ] }
shares:
  nfs:
    - dataset: nookci/k8s
      children: true
      clients: [ { hosts: $address, access: rw, squash: none } ]
EOF
"${nookctl[@]}" apply -f "$work/nook.yaml"
"${nookctl[@]}" pki client --ca-key pki/ca-key.pem --name k8s --role provision -o "$work/pki"
"${nookctl[@]}" nvme-key "$host" >"$work/key"

sudo modprobe nvme-tcp
sudo systemd-run --unit=k3s-test "$k3s" server --write-kubeconfig="$KUBECONFIG" --write-kubeconfig-mode=644 \
  --node-name="$node" --node-ip="$address" --disable=traefik,servicelb,metrics-server,local-storage --disable-cloud-controller --disable-helm-controller
for _ in $(seq 90); do
  if k get node "$node" >/dev/null 2>&1; then break; fi
  sleep 2
done
k wait --for=condition=Ready "node/$node" --timeout=180s
docker save "$image" | sudo "$k3s" ctr -n k8s.io images import -

k create namespace nook-csi
k label namespace nook-csi pod-security.kubernetes.io/enforce=privileged
k -n nook-csi create secret generic nook-csi-host --from-file=ca.crt=pki/ca.pem \
  --from-file=tls.crt="$work/pki/k8s.pem" --from-file=tls.key="$work/pki/k8s-key.pem"
k -n nook-csi create secret generic nook-csi-nvme --from-file="$node=$work/key"
# It has to run the image that was just built without being told.
grep -q "image: \"$image\"" <<<"$(helm template nook-csi "$chart" --set host="$address")" ||
  { echo "the chart is for another image than $image" >&2; false; }
helm install nook-csi "$chart" -n nook-csi --set host="$address"
k -n nook-csi rollout status deploy/nook-csi-controller ds/nook-csi-node --timeout=240s

# claim NAME CLASS MODE, and pod NAME CLAIM COMMAND
claim() {
  k apply -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata: { name: $1 }
spec:
  storageClassName: $2
  accessModes: [ $3 ]
  resources: { requests: { storage: 64Mi } }
EOF
}
pod() {
  k apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata: { name: $1 }
spec:
  terminationGracePeriodSeconds: 1
  securityContext: { runAsUser: 1000, runAsGroup: 1000, fsGroup: 1000 }
  containers:
    - name: app
      image: registry.k8s.io/e2e-test-images/busybox:1.38.0-1
      command: [ sh, -ec, "$3; sleep 3600" ]
      volumeMounts: [ { name: data, mountPath: /data } ]
  volumes: [ { name: data, persistentVolumeClaim: { claimName: $2 } } ]
EOF
  k wait --for=condition=Ready "pod/$1" --timeout=180s
}
# size POD: of its volume, in MiB
size() { k exec "$1" -- df -m /data | awk 'NR > 1 && NF >= 5 {print $(NF - 4)}'; }
grow() {
  k patch pvc "$1" -p '{"spec":{"resources":{"requests":{"storage":"128Mi"}}}}'
  for _ in $(seq 60); do
    if [ "$(size "$2")" -gt 100 ]; then return; fi
    sleep 3
  done
  echo "$1 never grew" >&2
  false
}

claim files nook-files ReadWriteMany
claim disk nook-block ReadWriteOnce
pod writer files 'echo hello >/data/hello; sync'
pod reader files 'grep hello /data/hello'
pod db disk 'echo hello >/data/hello; sync'
sudo zfs list -r -t filesystem,volume nookci/k8s
"${nookctl[@]}" nvme
grow files writer
grow disk db
k delete pod db
pod db disk 'grep hello /data/hello'
k exec db -- sh -c 'test "$(stat -c %g /data)" = 1000'

k delete pod --all
k delete pvc --all
for _ in $(seq 60); do
  if [ -z "$(k get pv -o name)" ]; then break; fi
  sleep 2
done
test -z "$(k get pv -o name)"
test "$(sudo zfs list -H -o name -r nookci/k8s)" = nookci/k8s
helm uninstall nook-csi -n nook-csi
echo "CSI test passed"
