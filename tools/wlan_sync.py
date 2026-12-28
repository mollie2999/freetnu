#!/usr/bin/env python3
"""The wireless drivers that come from Linux: copy them, prove the copy.

kernel/compat/bsd/linuxwlan has a directory for each family of drivers and
include/, core/ and sim/, which are FreeTNU's (include/net and a few headers of
include/linux began as those of FreeBSD's LinuxKPI, and say so). A driver is taken from
FreeBSD's tree where FreeBSD has it, or from Linux's; either way as Linux
compiles it: what is only for FreeBSD is taken out (unifdef), and OpenBSD's
names take the place of Linux's for a lock, a timer, a page (REWRITE).
FreeTNU's changes to a driver are inside `#if defined(__FreeTNU__)` or
`#ifdef __FreeTNU__` blocks: without the blocks the file is the original
again.

usage: tools/wlan_sync.py COMMAND
  check     every file of SYNC is there, may be used (its licence), and is the
            original outside the blocks. Exit 1 on drift
  pull      copy again the files that have no blocks
  changes   the files with blocks and how many lines are in them

SYNC: `from NAME DIR [TAG]` says where a tree is (below third_party); with a TAG
the files are those of that tag of the git repository, whatever is checked out.  Then
`dir HERE NAME THERE [-FILE...]`: all .c and .h of a directory but those, and
`file HERE NAME THERE [WHY]`: a file, and why it may be used where it does not
say so itself.
"""
import os, re, subprocess, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import drm_sync as d

ROOT = os.path.join(d.REPO, "kernel", "compat", "bsd", "linuxwlan")
MAIN = os.environ.get("FREETNU_THIRD_PARTY", os.path.join(d.REPO, "third_party"))
REWRITE = [(r"\bstruct mutex\b", "struct rwlock"), (r"\bstruct rw_semaphore\b", "struct rwlock"),
           (r"\bstruct timer_list\b", "struct timeout"), (r"\bstruct page\b", "struct vm_page"),
           (r"\bstruct task_struct\b", "struct proc"), (r"\bmsleep\(", "drm_msleep("), (r"\bLIST_HEAD\(", "DRM_LIST_HEAD("),
           (r"(\S+)\.expires = (.*);\n\s*add_timer\(&\1\);", r"mod_timer(&\1, \2);"), (r"&wiphy->dev\b", "wiphy->dev")]
TAG = re.compile(r"SPDX-License-Identifier:\s*(.*?)(\s*\*/)?\s*$", re.M)
TEXT = ("Permission to use, copy, modify, and/or distribute", "Redistribution and use in source and binary forms")

def free(text):
    """May the file be used beside code under the GPL and beside code that is not?"""
    m = TAG.search(text)
    return any(w in m.group(1) for w in ("BSD", "ISC", "MIT")) if m else any(w in text for w in TEXT)

def git(tree, *args):
    r = subprocess.run(["git", "-C", tree[0], *args], capture_output=True)
    if r.returncode: sys.exit(f"{tree[0]}: {r.stderr.decode()}")
    return r.stdout.decode("utf-8", "replace")

# where a file or a directory is: (tree, path in it); a tree is (directory, tag or None)
def names(there):
    tree, path = there
    return git(tree, "ls-tree", "--name-only", f"{tree[1]}:{path}").split() if tree[1] else os.listdir(os.path.join(tree[0], path))

def original(there):
    tree, path = there
    text = git(tree, "show", f"{tree[1]}:{path}") if tree[1] else d.read(os.path.join(tree[0], path))
    if "__FreeBSD" in text or "__linux__" in text:
        r = subprocess.run(["unifdef", "-B", "-D__linux__", "-U__FreeBSD__", "-U__FreeBSD_version"], input=text.encode(), capture_output=True)
        if r.returncode > 1: sys.exit(f"{path}: {r.stderr.decode()}")
        text = r.stdout.decode()
    for a, b in REWRITE: text = re.sub(a, b, text)
    return text

def files():
    trees, out = {}, []
    for line in d.read(os.path.join(ROOT, "SYNC")).splitlines():
        p = line.split()
        if not p or p[0].startswith("#"): continue
        if p[0] == "from": trees[p[1]] = (os.path.join(MAIN, p[2]), p[3] if len(p) > 3 else None)
        elif p[0] == "file": out.append((p[1], (trees[p[2]], p[3]), p[4:]))
        elif p[0] == "dir":
            for f in sorted(names((trees[p[2]], p[3]))):
                if f.endswith((".c", ".h")) and "-" + f not in p[4:]: out.append((f"{p[1]}/{f}", (trees[p[2]], f"{p[3]}/{f}"), []))
    return out

def main():
    if sys.argv[1:] not in (["check"], ["pull"], ["changes"]): print(__doc__); return 2
    what, bad, total = sys.argv[1], 0, 0
    for here, there, notes in files():
        path = os.path.join(ROOT, here)
        mine = d.read(path) if os.path.exists(path) else None
        if what == "changes":
            if mine and d.patched(mine): n = len(mine.split("\n")) - len(d.strip_freetnu(mine).split("\n")); total += n; print(f"{n:5} {here}")
            continue
        text = original(there)
        if not free(text) and not notes: print(f"{here}: no licence that allows this"); bad += 1; continue
        if mine == text: continue
        if what == "pull" and (mine is None or not d.patched(mine)):
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w", encoding="latin-1") as f: f.write(text)
            print(f"{here}: copied"); continue
        if mine is None: print(f"{here}: missing"); bad += 1
        elif d.strip_freetnu(mine) != text: print(f"{here}: is not the original outside the blocks"); bad += 1
    if what == "changes": print(f"{total:5} lines in all")
    else: print(f"{len(files())} files, {bad} wrong")
    return bad != 0

if __name__ == "__main__": sys.exit(main())
