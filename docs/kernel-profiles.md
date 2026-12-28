# Kernel profiles and settings

A desktop wants a click to be answered at once; a server wants to spend its
time on work and not on switching between tasks. A profile sets the values that
matter for this together.

```bash
cat /proc/sys/kernel/profile          # balanced
sudo sysctl kernel.profile=server     # until the next boot
echo 'kernel.profile = server' | sudo tee /etc/sysctl.d/10-profile.conf   # for good
```

`profile=server` on the kernel command line does the same from the first moment,
for this start; `10-profile.conf` is passed over then.

| | `balanced` (default) | `desktop` | `server` |
|---|---|---|---|
| time slice (`kernel.sched_timeslice_ms`) | 10 | 5 | 20 |
| wake-up preemption after (`kernel.sched_wakeup_granularity_ms`) | 4 | 1 | 10 |
| write-back starts at (`vm.dirty_background_bytes`) | 1/16 of the memory, 16–256 MiB | 1/32, 8–64 MiB | 1/8, 32–1024 MiB |

Tasks share the processors by the time they had: whoever had least of it is
next. `nice` weighs that time: each step is a quarter more or less, so `nice 5`
gets a third of what `nice 0` gets beside it. `SCHED_IDLE` (`chrt -i 0`) gets what
nobody else wants, and `cpu.weight` of a control group counts for each task in it.

**Time slice**: how long a task may run while others wait for the CPU. With more
than two that want it, it becomes shorter, down to a quarter.

**Wake-up preemption**: a task that was waiting for something (a key, a packet)
and can go on takes the CPU from one that had this many milliseconds more than it
since it fell asleep. A sleep counts for one time slice at most, however long it
was, so nobody can keep the others waiting by sleeping a lot. 0 switches it off:
the task then waits for its turn.

A task that wakes up goes to a processor that has nothing to do, the one it ran on
or one near that if possible; if all are busy, to one where it may go first, and
that one is interrupted for it.

**Write-back**: how much changed file data may be in memory before the kernel
starts writing it to the disk. Larger means fewer, longer writes, and more that a
power failure can lose if the program did not call `fsync`. Data is also
written after a while when it stays below the limit.

Sleeps end when they should: each processor sets its timer for the next one that
ends there, so a program that waits for 6.94 ms (a picture at 144 Hz) does not wait
for a clock tick on top. `prctl(PR_SET_TIMERSLACK)` says how much later a sleep may
end, so that several end together and an idle machine wakes up less often: 50 µs
unless a program asks for something else, nothing for real time.

Measured in QEMU (four emulated CPUs, `tests/progs/latency.c`, median):

| | nothing else runs | 4 programs compute | 16 programs compute |
|---|---|---|---|
| a sleep ends too late by | 0.2 ms | 0.2 ms | 0.3 ms |
| a message to another program and back | 0.1 ms | 0.2 ms | 0.3 ms |

(Before 0.7.0: 1 ms, 7 ms and 7 ms; 0.1 ms, 11 ms and 42 ms.) The emulated machine
is slow and the figures vary; the order is what counts. `/proc/sched_debug` says
how long tasks that woke up waited for a processor on a real one
(`woken_waited_us`: how many up to so many microseconds; `longest_us` since it was
read the last time).
Nothing else depends on the profile. In particular the console and the
framebuffer do no work while nothing is drawn, so a server gains nothing from
switching them off.

## Real time

A task with `SCHED_FIFO` or `SCHED_RR` (`chrt -r 10 PROGRAM`, or what a desktop
and a sound server ask for themselves) goes before every ordinary one: it takes
the processor as soon as it has something to do, the higher priority first, and
does not queue for the kernel's lock either. Interrupts of devices do not queue
for it either. All such tasks together get 95 % of the time of the processors,
so that one that never stops leaves the others something. `SCHED_RESET_ON_FORK`
works as on Linux: what the task starts is ordinary again. Without
`CAP_SYS_NICE` the limit `RLIMIT_RTPRIO` (`ulimit -r`) says how high one may go.

The sessions that the login screen starts have a limit of 20
(`/etc/bootd/scripts/sddm.sh`; an update brings it to installed systems too): KWin
then takes `SCHED_RR` 1 for itself, PipeWire and WirePlumber `SCHED_FIFO` 20 for
the threads that carry the sound. What they start is ordinary. `chrt -p PID` shows it.

Sixteen busy programs beside a desktop that draws an animation, in QEMU with six
emulated CPUs: 12 pictures a second with ordinary priority, the longest pause
158 ms; 53 a second with `SCHED_RR`, the longest pause 29 ms (55 and 25 ms with
nothing else running).

A processor with nothing to do sleeps, and the deeper it does the longer it needs
to come back: up to a millisecond on Intel's. The two deepest steps are left out
while somebody uses the machine (input or a new picture in the last 100 ms). A
program that wants it faster holds `/dev/cpu_dma_latency` open and writes how many
microseconds it can bear (four bytes, or hexadecimal digits); the smallest number
counts until the file is closed. `cstate=1` on the boot line leaves out all of them.

`/proc/lock_stat` shows how long the kernel's lock was held for what, and how
long processors waited for it: in the queue, and (`first_`) before it.

## Other settings

| Name | Default | Effect |
|---|---|---|
| `net.core.somaxconn` | 4096 | upper limit for the backlog of `listen(2)` |
| `net.ipv4.ip_local_port_range` | 32768 60999 | ports for outgoing connections |
| `net.ipv4.tcp_fin_timeout` | 60 | seconds a closed connection waits for the other side to close |
| `net.ipv4.tcp_keepalive_time`, `_intvl`, `_probes` | 7200, 75, 9 | keepalive for programs that switch it on without own values |

The `net.ipv4` values count for IPv6 too. Values out of range are refused
(`Invalid argument`). All other files below `/proc/sys` only inform: writing
to them fails with `Operation not permitted`, because nothing would change.

## sysctl

```
sysctl NAME...            show
sysctl NAME=VALUE...      set (also with -w)
sysctl -a                 show everything
sysctl -p [FILE]          apply a file (default /etc/sysctl.conf)
sysctl --system           apply /etc/sysctl.d/*.conf in order of their names, then /etc/sysctl.conf
```

The unit `06-sysctl` runs `sysctl --system` early at boot. So the order is:
kernel command line, `/etc/sysctl.d`, `/etc/sysctl.conf`; the last one wins.
Writing `kernel.profile` sets all three values of the table above again: put
single values **after** the profile, in the same file or a later one.

Tests: `tests/qemu/net_test.py sysctl disk`.
