#!/bin/sh
# Fixture for the disposable QEMU guest. Requires its loopback SSH server,
# root-owned host keys, isolated gitfixture user, and Git binaries in /bin.
set -eu
case "$1" in
    config|wrong-key)
        pin=/etc/ssh-pin
        if [ "$1" = wrong-key ]; then pin=/etc/ssh-pin-wrong; fi
        printf '{"48085":{"ssh":"/bin/ssh","known_hosts":"%s","host":"127.0.0.1","port":38085,"user":"gitfixture","repository":"/run/taru-ssh/repository"}}' "$pin"
        ;;
    clone)
        nsenter -t "$2" -n /bin/git clone http://127.0.0.1:48085 /run/taru-ssh/clone
        grep 'verified content' /run/taru-ssh/clone/README
        if nsenter -t "$2" -n /bin/git -C /run/taru-ssh/clone push --dry-run origin HEAD > /run/taru-ssh/push.log 2>&1; then
            echo "push unexpectedly succeeded" >&2
            exit 1
        fi
        grep '403' /run/taru-ssh/push.log
        ;;
    start)
        mkdir -p /run/taru-ssh /var/empty /run/sshd
        chmod 755 /run/taru-ssh /var/empty /run/sshd
        git init -q /run/taru-ssh/repository
        printf 'verified content\n' > /run/taru-ssh/repository/README
        git -C /run/taru-ssh/repository add README
        git -C /run/taru-ssh/repository -c user.name=Fixture -c user.email=fixture@example.test commit -qm 'fixture'
        chown -R 65532:65532 /run/taru-ssh/repository
        cat > /run/taru-ssh/sshd_config <<'EOF'
Port 38085
ListenAddress 127.0.0.1
HostKey /etc/ssh-test-key
PidFile /run/taru-ssh/sshd.pid
UsePAM no
PermitRootLogin no
PasswordAuthentication yes
PermitEmptyPasswords yes
KbdInteractiveAuthentication no
AllowUsers gitfixture
DisableForwarding yes
ForceCommand /bin/git-fixture
EOF
        cat > /bin/git-fixture <<'EOF'
#!/bin/sh
case "${SSH_ORIGINAL_COMMAND:-}" in
    "git-upload-pack --stateless-rpc --advertise-refs /run/taru-ssh/repository")
        exec /bin/git upload-pack --stateless-rpc --advertise-refs /run/taru-ssh/repository ;;
    "git-upload-pack --stateless-rpc /run/taru-ssh/repository")
        exec /bin/git upload-pack --stateless-rpc /run/taru-ssh/repository ;;
    *) exit 1 ;;
esac
EOF
        chmod 755 /bin/git-fixture
        /bin/sshd -f /run/taru-ssh/sshd_config -E /run/taru-ssh/sshd.log
        ;;
esac
