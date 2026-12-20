#!/bin/sh
set -e
mkdir -p /run/sshd
/usr/sbin/sshd -f /etc/ssh/sshd_config_full -D &
/usr/sbin/sshd -f /etc/ssh/sshd_config_none -D &
exec /usr/sbin/sshd -f /etc/ssh/sshd_config_kbd -D
