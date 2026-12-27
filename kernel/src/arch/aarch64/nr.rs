//! System calls have numbers of their own on every processor. The kernel uses
//! those of x86_64 everywhere; this is what the numbers of 64-bit ARM (the
//! "generic" ones of new architectures) are there. From 424 on all agree.

pub const CLONE: u64 = 220;
/// A call that does not exist, on neither.
const NONE: u16 = 0xffff;

#[rustfmt::skip]
static KNOWN: [u16; 295] = [
    // io_setup ... io_getevents, setxattr ... fremovexattr, getcwd, lookup_dcookie, eventfd2
    206, 207, 209, 210, 208, 188, 189, 190, 191, 192, 193, 194, 195, 196, 197, 198, 199, 79, 212, 290,
    // 20: epoll_create1, epoll_ctl, epoll_pwait, dup, dup3, fcntl, inotify_*, ioctl, ioprio_*, flock, mknodat, mkdirat, unlinkat, symlinkat, linkat, renameat, umount2
    291, 233, 281, 32, 292, 72, 294, 254, 255, 16, 251, 252, 73, 259, 258, 263, 266, 265, 264, 166,
    // 40: mount, pivot_root, nfsservctl, statfs, fstatfs, truncate, ftruncate, fallocate, faccessat, chdir, fchdir, chroot, fchmod, fchmodat, fchownat, fchown, openat, close, vhangup, pipe2
    165, 155, 180, 137, 138, 76, 77, 285, 269, 80, 81, 161, 91, 268, 260, 93, 257, 3, 153, 293,
    // 60: quotactl, getdents64, lseek, read, write, readv, writev, pread64, pwrite64, preadv, pwritev, sendfile, pselect6, ppoll, signalfd4, vmsplice, splice, tee, readlinkat, newfstatat
    179, 217, 8, 0, 1, 19, 20, 17, 18, 295, 296, 40, 270, 271, 289, 278, 275, 276, 267, 262,
    // 80: fstat, sync, fsync, fdatasync, sync_file_range, timerfd_*, utimensat, acct, capget, capset, personality, exit, exit_group, waitid, set_tid_address, unshare, futex, set_robust_list
    5, 162, 74, 75, 277, 283, 286, 287, 280, 163, 125, 126, 135, 60, 231, 247, 218, 272, 202, 273,
    // 100: get_robust_list, nanosleep, getitimer, setitimer, kexec_load, init_module, delete_module, timer_*, clock_settime, clock_gettime, clock_getres, clock_nanosleep, syslog, ptrace, sched_setparam, sched_setscheduler
    274, 35, 36, 38, 246, 175, 176, 222, 224, 225, 223, 226, 227, 228, 229, 230, 103, 101, 142, 144,
    // 120: sched_*, restart_syscall, kill, tkill, tgkill, sigaltstack, rt_sig*
    145, 143, 203, 204, 24, 146, 147, 148, 219, 62, 200, 234, 131, 130, 13, 14, 127, 128, 129, 15,
    // 140: setpriority, getpriority, reboot, set*id, times, setpgid, getpgid, getsid, setsid, getgroups, setgroups
    141, 140, 169, 114, 106, 113, 105, 117, 118, 119, 120, 122, 123, 100, 109, 121, 124, 112, 115, 116,
    // 160: uname, sethostname, setdomainname, getrlimit, setrlimit, getrusage, umask, prctl, getcpu, gettimeofday, settimeofday, adjtimex, getpid, getppid, getuid, geteuid, getgid, getegid, gettid, sysinfo
    63, 170, 171, 97, 160, 98, 95, 157, 309, 96, 164, 159, 39, 110, 102, 107, 104, 108, 186, 99,
    // 180: mq_*, msgget, msgctl, msgrcv, msgsnd, semget, semctl, semtimedop, semop, shmget, shmctl, shmat, shmdt, socket, socketpair
    240, 241, 242, 243, 244, 245, 68, 71, 70, 69, 64, 66, 220, 65, 29, 31, 30, 67, 41, 53,
    // 200: bind, listen, accept, connect, getsockname, getpeername, sendto, recvfrom, setsockopt, getsockopt, shutdown, sendmsg, recvmsg, readahead, brk, munmap, mremap, add_key, request_key, keyctl
    49, 50, 43, 42, 51, 52, 44, 45, 54, 55, 48, 46, 47, 187, 12, 11, 25, 248, 249, 250,
    // 220: clone, execve, mmap, fadvise64, swapon, swapoff, mprotect, msync, mlock, munlock, mlockall, munlockall, mincore, madvise, remap_file_pages, mbind, get_mempolicy, set_mempolicy, migrate_pages, move_pages
    56, 59, 9, 221, 167, 168, 10, 26, 149, 150, 151, 152, 27, 28, 216, 237, 239, 238, 256, 279,
    // 240: rt_tgsigqueueinfo, perf_event_open, accept4, recvmmsg; 244 to 259 are free
    297, 298, 288, 299, NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE,
    // 260: wait4, prlimit64, fanotify_*, name_to_handle_at, open_by_handle_at, clock_adjtime, syncfs, setns, sendmmsg, process_vm_readv, process_vm_writev, kcmp, finit_module, sched_setattr, sched_getattr, renameat2, seccomp, getrandom, memfd_create
    61, 302, 300, 301, 303, 304, 305, 306, 308, 307, 310, 311, 312, 313, 314, 315, 316, 317, 318, 319,
    // 280: bpf, execveat, userfaultfd, membarrier, mlock2, copy_file_range, preadv2, pwritev2, pkey_*, statx, io_pgetevents, rseq, kexec_file_load
    321, 322, 323, 324, 325, 326, 327, 328, 329, 330, 331, 332, 333, 334, 320,
];

/// FreeTNU's own programs (userland/src/sys.rs) name calls by the kernel's
/// numbers, from here on: they use some that ARM never had.
pub const DIRECT: u64 = 0x1_0000;

pub fn known(n: u64) -> u64 { if n >= DIRECT { n - DIRECT } else if n >= 424 { n } else { KNOWN.get(n as usize).copied().unwrap_or(NONE) as u64 } }
/// The other way round, for a call the kernel makes itself.
pub fn own(n: u64) -> u64 { if n >= 424 { n } else { KNOWN.iter().position(|k| *k as u64 == n).map_or(DIRECT + n, |i| i as u64) } }
