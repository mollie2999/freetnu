# The program that an iPhone asks whether its owner trusts this computer: until
# they do, its personal hotspot gives no network. (Package: usbmuxd)
test -x /usr/sbin/usbmuxd || exit 0
mkdir -p /var/lib/lockdown
chmod 700 /var/lib/lockdown
rm -f /run/usbmuxd.pid
exec /usr/sbin/usbmuxd -f
