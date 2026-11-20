"""Read-only remote Git metadata fingerprint; invoked explicitly through Buildr exec.

Never restore unknown metadata. Differences quarantine the allocation instead.
Only hashes, modes, paths and symlink targets leave the workspace, not config values.
"""
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess


def git(*args):
    return subprocess.check_output(["git", *args], stderr=subprocess.PIPE)


snapshot = {}
size = 0
entries = 0


def record(path):
    global size, entries
    path = Path(os.path.abspath(path))
    key = str(path)
    if key in snapshot:
        return
    try:
        metadata = path.lstat()
    except FileNotFoundError:
        snapshot[key] = {"missing": True}
        return
    entries += 1
    if entries > 4096:
        raise RuntimeError("Git metadata exceeds safe snapshot entry bound")
    item = {"mode": stat.S_IMODE(metadata.st_mode)}
    snapshot[key] = item
    if stat.S_ISLNK(metadata.st_mode):
        item["symlink"] = os.readlink(path)
        record(path.resolve(strict=True))
    elif stat.S_ISREG(metadata.st_mode):
        size += metadata.st_size
        if size > 4 * 1024 * 1024:
            raise RuntimeError("Git metadata exceeds safe snapshot byte bound")
        item["sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
    elif stat.S_ISDIR(metadata.st_mode):
        item["directory"] = True
        for child in sorted(path.iterdir()):
            record(child)
    else:
        raise RuntimeError("Unsupported Git metadata file type")


# Fingerprint indirection/root permissions without traversing object databases,
# indexes, refs, or reflogs which our own fixture commits legitimately change.
dotgit = Path(".git")
if dotgit.is_symlink():
    snapshot["dotgit_symlink"] = {"target": os.readlink(dotgit), "resolved": str(dotgit.resolve(strict=True)), "mode": stat.S_IMODE(dotgit.lstat().st_mode)}
elif dotgit.is_file():
    record(dotgit)
else:
    snapshot["dotgit_directory"] = {"path": str(dotgit.resolve()), "mode": stat.S_IMODE(dotgit.stat().st_mode)}
for args in (("--absolute-git-dir",), ("--git-common-dir",)):
    root = Path(os.fsdecode(git("rev-parse", *args).rstrip(b"\n"))).resolve()
    snapshot["git_root:" + str(root)] = {"mode": stat.S_IMODE(root.stat().st_mode)}

# Include effective values and all loaded config origins, including includes.
config = git("config", "--null", "--show-origin", "--show-scope", "--list")
snapshot["effective_config_sha256"] = hashlib.sha256(config).hexdigest()
for field in config.split(b"\0"):
    if field.startswith(b"file:"):
        record(os.fsdecode(field[5:]))

# Explicitly include missing files and complete hook/info trees so creation,
# deletion, permission changes and external core.hooksPath targets are visible.
for relative in ("config", "config.worktree", "hooks", "info", "commondir"):
    record(os.fsdecode(git("rev-parse", "--git-path", relative).rstrip(b"\n")))
for name in ("GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"):
    if os.environ.get(name):
        record(os.environ[name])
for path in (Path.home() / ".gitconfig", Path.home() / ".config/git/config", Path("/etc/gitconfig")):
    record(path)
print(json.dumps(snapshot, sort_keys=True, separators=(",", ":")))
