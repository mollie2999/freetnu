# What a desktop session may ask for (tests/qemu/rt.txt): real time up to the
# limit it was given, and what it starts is ordinary again
ulimit -r 20
su liveuser -c 'ulimit -r
chrt -R -r 5 tsh -c "chrt -p \$\$; tsh -c \"chrt -p \\\$\\\$\""
chrt -r 21 true || echo too high' 2>&1 | tr '\n' ' ' | sed "s/pid [0-9]*'s current scheduling //g"
echo
