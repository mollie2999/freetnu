# Start the drivers of the wireless cards that are images of their own, those
# written for Linux: the kernel picks them by the cards nobody has taken. For
# one that is plugged in later it does so by itself.
#
# A driver that hangs the machine while it starts would do so at every boot:
# the marker is on disk while they start, and a boot that finds it leaves them
# off. (With another kernel they are other drivers.) To leave one off for good,
# write rtw89=off on the kernel's command line.
L=/proc/sys/kernel/kmod_load
test -e $L || exit 0
test -e /lib/modules/freetnu/modules.wlan || exit 0
M=/var/lib/wlan/loading
K=$(uname -r)
test "$(cat $M 2>/dev/null)" = "$K" && echo "wlan: the previous boot stopped while a wireless driver was starting, so they stay off (to retry: sudo rm $M)" && exit 0
grep -q "recognized\|native" /proc/wlandevs || { echo @wlan > $L; exit 0; }
mkdir -p /var/lib/wlan
echo "$K" > $M
sync
echo @wlan > $L
r=$?
rm -f $M
sync
exit $r
