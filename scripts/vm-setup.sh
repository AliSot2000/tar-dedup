#!/usr/bin/env bash
# Reproducible Fedora VM setup for the tar-dedup test suite.
#
# Run this inside the VM, as root:
#     sudo VM_USER=testuser ./scripts/vm-setup.sh
#
# It installs the Rust toolchain and the native libraries needed by the full
# test suite, enables sshd, prepares the test stage directories, and verifies
# the SELinux/btrfs capabilities the tests expect.
#
# Optional:
#   VM_USER=testuser                 target user (default: SUDO_USER or testuser)
#   AUTHORIZED_KEY_FILE=/path/key    append this public key to the user's authorized_keys
#
# It does not change the SELinux policy or enable SELinux; the VM must already be
# running Fedora with SELinux enabled and enforcing.
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "run as root: sudo VM_USER=testuser $0" >&2
    exit 1
fi

VM_USER="${VM_USER:-${SUDO_USER:-testuser}}"
if ! id "$VM_USER" >/dev/null 2>&1; then
    echo "VM_USER '$VM_USER' does not exist" >&2
    exit 1
fi

user_home="$(getent passwd "$VM_USER" | cut -d: -f6)"
user_group="$(id -gn "$VM_USER")"

if ! command -v dnf >/dev/null 2>&1; then
    echo "this setup script currently supports Fedora/dnf only" >&2
    exit 1
fi

echo "==> installing build/test packages"
dnf install -y \
    curl \
    gcc \
    gcc-c++ \
    make \
    clang \
    clang-libs \
    libselinux-devel \
    libacl-devel \
    xz-devel \
    bzip2-devel \
    libzstd-devel \
    zlib-devel \
    pkgconf-pkg-config \
    git \
    rsync \
    acl \
    attr \
    btrfs-progs \
    openssh-server \
    policycoreutils

echo "==> installing Rust stable for $VM_USER"
if [ -x "$user_home/.cargo/bin/cargo" ]; then
    runuser -u "$VM_USER" -- env HOME="$user_home" \
        "$user_home/.cargo/bin/rustup" update stable
else
    runuser -u "$VM_USER" -- env HOME="$user_home" bash -lc \
        'curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | \
         sh -s -- -y --profile minimal --default-toolchain stable'
fi

echo "==> enabling sshd"
systemctl enable --now sshd

if systemctl is-active --quiet firewalld 2>/dev/null; then
    echo "==> allowing SSH through firewalld"
    firewall-cmd --permanent --add-service=ssh >/dev/null
    firewall-cmd --reload >/dev/null
fi

echo "==> preparing test stage"
install -d -m 700 -o "$VM_USER" -g "$user_group" \
    "$user_home/.tar-dedup-vm" \
    "$user_home/.tar-dedup-vm/logs" \
    "$user_home/tmp"

if [ -n "${AUTHORIZED_KEY_FILE:-}" ]; then
    if [ ! -r "$AUTHORIZED_KEY_FILE" ]; then
        echo "AUTHORIZED_KEY_FILE is not readable: $AUTHORIZED_KEY_FILE" >&2
        exit 1
    fi
    echo "==> installing SSH public key for $VM_USER"
    key="$(tr -d '\r' < "$AUTHORIZED_KEY_FILE")"
    install -d -m 700 -o "$VM_USER" -g "$user_group" "$user_home/.ssh"
    touch "$user_home/.ssh/authorized_keys"
    chown "$VM_USER:$user_group" "$user_home/.ssh/authorized_keys"
    chmod 600 "$user_home/.ssh/authorized_keys"
    if ! grep -qxF "$key" "$user_home/.ssh/authorized_keys"; then
        printf '%s\n' "$key" >> "$user_home/.ssh/authorized_keys"
    fi
fi

echo "==> verification"
echo "user:        $VM_USER"
echo "home:        $user_home"
echo "filesystem:  $(findmnt -no FSTYPE -T "$user_home")"
echo "selinux:     $(getenforce 2>/dev/null || echo unknown)"
echo "sshd:        $(systemctl is-active sshd 2>/dev/null || true)"
runuser -u "$VM_USER" -- env HOME="$user_home" \
    bash -lc 'source "$HOME/.cargo/env" && cargo --version && rustc --version'

if [ "$(findmnt -no FSTYPE -T "$user_home")" != "btrfs" ]; then
    echo "warning: home is not btrfs; the full suite expects a btrfs test VM" >&2
fi
if [ "$(getenforce 2>/dev/null || echo unknown)" != "Enforcing" ]; then
    echo "warning: SELinux is not Enforcing; the extended-attributes suite may fail" >&2
fi

echo "==> setup complete"
