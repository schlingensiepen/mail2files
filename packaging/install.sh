#!/bin/sh
# Installs mail2files from an unpacked release archive as a systemd service.
# Run as root from the archive directory. The configuration is never
# touched; the unit and the sysusers file are replaced, so local changes to
# the unit belong into a drop-in (`systemctl edit mail2files`).
set -eu

here=$(cd "$(dirname "$0")" && pwd)

install -m 0755 "$here/mail2files" /usr/local/bin/mail2files
install -m 0644 "$here/systemd/mail2files.service" /etc/systemd/system/mail2files.service
install -m 0644 "$here/systemd/mail2files.sysusers" /usr/lib/sysusers.d/mail2files.conf
systemd-sysusers /usr/lib/sysusers.d/mail2files.conf
# The unit creates it too (StateDirectory); needed for `mail2files reconcile`
# (for example a dry run) before the first start.
install -d -o mail2files -g mail2files -m 0750 /var/lib/mail2files

install -d -m 0755 /etc/mail2files
install -m 0644 "$here/mail2files.toml.example" /etc/mail2files/mail2files.toml.example
if [ ! -e /etc/mail2files/mail2files.toml ]; then
    echo "No configuration yet: create /etc/mail2files/mail2files.toml"
    echo "(see mail2files.toml.example next to it)."
fi

systemctl daemon-reload
echo "Installed $(/usr/local/bin/mail2files --version)."
echo "Next: mail2files --config /etc/mail2files/mail2files.toml --check-config"
echo "      systemctl enable --now mail2files"
