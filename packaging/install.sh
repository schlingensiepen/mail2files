#!/bin/sh
# Installs mail2files from an unpacked release archive as a systemd service.
# Run as root from the archive directory. Existing configuration is kept.
set -eu

here=$(cd "$(dirname "$0")" && pwd)

install -m 0755 "$here/mail2files" /usr/local/bin/mail2files
install -m 0644 "$here/systemd/mail2files.service" /etc/systemd/system/mail2files.service
install -m 0644 "$here/systemd/mail2files.sysusers" /usr/lib/sysusers.d/mail2files.conf
systemd-sysusers /usr/lib/sysusers.d/mail2files.conf

install -d -m 0755 /etc/mail2files
if [ ! -e /etc/mail2files/mail2files.toml ]; then
    install -m 0640 -g mail2files "$here/mail2files.toml.example" /etc/mail2files/mail2files.toml
    echo "Installed an example configuration: edit /etc/mail2files/mail2files.toml"
fi
install -m 0644 "$here/mail2files.toml.example" /etc/mail2files/mail2files.toml.example

systemctl daemon-reload
echo "Installed $(/usr/local/bin/mail2files --version)."
echo "Next: mail2files --config /etc/mail2files/mail2files.toml --check-config"
echo "      systemctl enable --now mail2files"
