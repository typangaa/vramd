#!/usr/bin/env bash
# Boot an Ubuntu VM, run before/*.sh, reboot, run after/*.sh. See README.md.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
cache=${VRAMD_VM_CACHE:-$HOME/.cache/vramd-vm}
url=https://cloud-images.ubuntu.com/releases/noble/release
image=ubuntu-24.04-server-cloudimg-amd64.img

die() { echo "vm: $*" >&2; exit 2; }
for tool in qemu-system-x86_64 qemu-img ssh scp ssh-keygen python3 curl; do
    command -v "$tool" >/dev/null || die "missing $tool"
done
[ -r /dev/kvm ] && [ -w /dev/kvm ] || die "no access to /dev/kvm"

bin=${VRAMD_BIN:-}
if [ -z "$bin" ]; then
    cargo build --release --locked --manifest-path "$repo/Cargo.toml"
    bin=${CARGO_TARGET_DIR:-$repo/target}/release/vramd
fi
[ -x "$bin" ] || die "no binary at $bin"

mkdir -p "$cache"
if [ ! -f "$cache/$image" ]; then
    echo "vm: downloading $image"
    curl -fsS "$url/SHA256SUMS" | grep " \*$image\$" >"$cache/$image.sha256" || die "no checksum for $image"
    curl -fL --no-progress-meter --retry 3 -o "$cache/$image.part" "$url/$image"
    echo "$(cut -d' ' -f1 "$cache/$image.sha256")  $cache/$image.part" | sha256sum -c --quiet ||
        die "checksum mismatch"
    mv "$cache/$image.part" "$cache/$image"
fi
(cd "$cache" && sha256sum -c --quiet "$image.sha256") || die "cached image is damaged, delete $cache/$image"

run=$(mktemp -d "$cache/run.XXXXXX")
qemu='' http=''
cleanup() {
    if [ -n "$qemu" ]; then kill "$qemu" 2>/dev/null || true; wait "$qemu" 2>/dev/null || true; fi
    if [ -n "$http" ]; then kill "$http" 2>/dev/null || true; wait "$http" 2>/dev/null || true; fi
    if [ -n "${VRAMD_VM_KEEP:-}" ]; then echo "vm: kept $run"; else rm -rf "$run"; fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Two packages for deb/*.sh: the current version and a newer one to upgrade to.
mkdir "$run/deb"
VRAMD_DEB_OUT=$run/deb "$repo/scripts/build-deb.sh" "$bin" >/dev/null
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)
VRAMD_DEB_VERSION=$version+vmtest2 VRAMD_DEB_OUT=$run/deb "$repo/scripts/build-deb.sh" "$bin" >/dev/null

free_port() { python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
http_port=$(free_port)
ssh_port=$(free_port)

# cloud-init reads its configuration over HTTP, so no seed ISO tool is needed.
mkdir "$run/seed"
ssh-keygen -q -t ed25519 -N '' -f "$run/key"
sed "s|@KEY@|$(cat "$run/key.pub")|" "$here/user-data" >"$run/seed/user-data"
echo "instance-id: vramd-vm" >"$run/seed/meta-data"
: >"$run/seed/vendor-data"
python3 -m http.server "$http_port" --bind 127.0.0.1 --directory "$run/seed" >"$run/http.log" 2>&1 &
http=$!

qemu-img create -q -f qcow2 -b "$cache/$image" -F qcow2 "$run/disk.qcow2" 10G
qemu-system-x86_64 -enable-kvm -cpu host -smp "${VRAMD_VM_CPUS:-4}" -m "${VRAMD_VM_MEM:-4G}" \
    -display none -monitor none -serial "file:$run/console.log" \
    -drive "file=$run/disk.qcow2,if=virtio" \
    -netdev "user,id=net,hostfwd=tcp:127.0.0.1:$ssh_port-:22" -device virtio-net-pci,netdev=net \
    -smbios "type=1,serial=ds=nocloud;s=http://10.0.2.2:$http_port/" &
qemu=$!

opts=(-i "$run/key" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null
    -o LogLevel=ERROR -o ConnectTimeout=5 -o BatchMode=yes -o ServerAliveInterval=5)
vm() { ssh "${opts[@]}" -p "$ssh_port" root@127.0.0.1 "$@"; }
boot_id() { vm cat /proc/sys/kernel/random/boot_id 2>/dev/null; }

# wait_boot [old boot id]: until ssh answers from a fully started system.
wait_boot() {
    local deadline=$((SECONDS + 300)) id
    while [ "$SECONDS" -lt "$deadline" ]; do
        kill -0 "$qemu" 2>/dev/null || break
        if id=$(boot_id) && [ "$id" != "${1:-}" ]; then
            # 2 means "done, with warnings".
            vm 'cloud-init status --wait >/dev/null; [ $? != 1 ]' && return 0
            break
        fi
        sleep 2
    done
    tail -n 40 "$run/console.log" >&2
    die "the VM did not come up"
}

echo "vm: booting"
wait_boot
scp -q "${opts[@]}" -P "$ssh_port" -r "$here/lib.sh" "$here/setup.sh" "$here/before" "$here/after" \
    "$repo/packaging/vramd.service" \
    "$repo/packaging/system" "$run/deb" "$bin" root@127.0.0.1:/root/
scp -q "${opts[@]}" -P "$ssh_port" "$here"/deb/*.sh root@127.0.0.1:/root/deb/
vm "mv /root/$(basename "$bin") /root/vramd.bin && bash /root/setup.sh" || die "guest setup failed"

passed=0 failed=0
phase() {
    local script name
    for script in "$here/$1"/*.sh; do
        name=$1/$(basename "$script")
        if vm "cd /root && timeout 120 bash --norc -euo pipefail -c '. ./lib.sh; . ./$name'" </dev/null; then
            echo "PASS $name"
            passed=$((passed + 1))
        else
            echo "FAIL $name"
            failed=$((failed + 1))
            echo "vm: vramd units after $name:" >&2
            vm "journalctl --no-pager -o short-precise -n 30 -u 'vramd*'
                systemctl show --no-pager -p Id,ActiveState,SubState,Result,NRestarts,ExecMainStatus 'vramd*'" >&2 || true
        fi
    done
}

phase before
echo "vm: rebooting"
old=$(boot_id)
vm systemctl reboot || true
wait_boot "$old"
phase after
phase deb

echo "vm: $passed passed, $failed failed in ${SECONDS}s"
if [ "$failed" -ne 0 ]; then
    echo "vm: alice's jobs and daemon log:" >&2
    vm ". /root/lib.sh; as alice vramd status" >&2 || true
    vm "journalctl --no-pager -n 50 _SYSTEMD_USER_UNIT=vramd.service" >&2 || true
    exit 1
fi
