# Executed only inside the bound Buildr project. Input is base64 JSON, never shell text.
import base64, fcntl, fnmatch, hashlib, json, os, stat, subprocess, sys, time
from urllib.parse import urlsplit

MAX_FILE = 8 * 1024 * 1024
MAX_TEXT = 24000
class Refusal(Exception):
    def __init__(self, code, message):
        self.code, self.message = code, message

def refuse(code, message):
    raise Refusal(code, message)

def components(path):
    if not isinstance(path, str) or not path or '\x00' in path or '\\' in path or path.startswith('/'):
        refuse('unsafe_path', 'path must be relative to the checkout')
    parts = path.split('/')
    if any(p in ('', '..', '.git') for p in parts) or any(p == '.' for p in parts if path != '.'):
        refuse('unsafe_path', 'empty, parent, and .git path components are forbidden')
    return [] if path == '.' else parts

def parent(root, path):
    parts = components(path)
    if not parts:
        refuse('unsafe_path', 'a file path is required')
    fd = os.dup(root)
    try:
        for part in parts[:-1]:
            nxt = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
            os.close(fd)
            fd = nxt
        return fd, parts[-1]
    except BaseException:
        os.close(fd)
        raise

def read_bytes(fd):
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode):
        refuse('not_file', 'expected a regular file')
    if info.st_size > MAX_FILE:
        refuse('file_too_large', 'file exceeds 8 MiB limit; narrow the request')
    chunks, size = [], 0
    while True:
        chunk = os.read(fd, 65536)
        if not chunk:
            break
        size += len(chunk)
        if size > MAX_FILE:
            refuse('file_too_large', 'file exceeds 8 MiB limit')
        chunks.append(chunk)
    return b''.join(chunks), info

def read_at(root, path):
    pfd, name = parent(root, path)
    try:
        fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=pfd)
        try:
            return read_bytes(fd)
        finally:
            os.close(fd)
    finally:
        os.close(pfd)

def text(data):
    if b'\0' in data:
        refuse('binary_file', 'binary file is not a text file')
    try:
        return data.decode('utf-8')
    except UnicodeDecodeError:
        refuse('binary_file', 'file is not UTF-8')

def walk(root, start, scan):
    # Start from a verified open descriptor, not a path that can be replaced by a
    # symlink between validation and fwalk. fwalk does not descend symlinks.
    components(start)
    if start == '.':
        startfd = os.dup(root)
    else:
        pfd, name = parent(root, start)
        try:
            startfd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=pfd)
        finally:
            os.close(pfd)
    try:
        seen = 0
        for directory, dirs, files, fd in os.fwalk('.', dir_fd=startfd, follow_symlinks=False):
            seen += len(dirs)
            if seen > 20000:
                scan['truncated'] = True
                return
            dirs[:] = sorted(d for d in dirs if d not in ('.git', 'node_modules', 'target', '.next') and not stat.S_ISLNK(os.stat(d, dir_fd=fd, follow_symlinks=False).st_mode))
            for name in sorted(files):
                seen += 1
                if seen > 20000:
                    scan['truncated'] = True
                    return
                if not stat.S_ISREG(os.stat(name, dir_fd=fd, follow_symlinks=False).st_mode):
                    continue
                relative = os.path.join(directory, name)
                relative = relative[2:] if relative.startswith('./') else relative
                yield relative if start == '.' else os.path.join(start, relative)
    finally:
        os.close(startfd)

def git(*args):
    # Hooks, fsmonitor, pagers, and repository Python modules must never execute
    # while verifying a binding or servicing a read-only task.
    env = {'PATH': '/usr/bin:/bin', 'GIT_CONFIG_NOSYSTEM': '1',
           'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_OPTIONAL_LOCKS': '0',
           'GIT_TERMINAL_PROMPT': '0'}
    return subprocess.run(['/usr/bin/git', '--no-optional-locks', '--no-pager',
                           '-c', 'core.fsmonitor=false', '-c', 'core.hooksPath=/dev/null',
                           *args], env=env, capture_output=True, text=True, timeout=10)

def remote_repo(remote):
    if remote.startswith('git@github.com:'):
        name = remote[len('git@github.com:'):]
    else:
        parsed = urlsplit(remote)
        if parsed.scheme not in ('https', 'ssh') or parsed.hostname != 'github.com':
            return None
        if parsed.password or parsed.port or parsed.query or parsed.fragment:
            return None
        if parsed.username not in (None, 'git'):
            return None
        name = parsed.path.lstrip('/')
    if name.endswith('.git'):
        name = name[:-4]
    parts = name.split('/')
    if len(parts) != 2 or any(not p or p in ('.', '..') for p in parts):
        return None
    return name

def verify(root, a):
    repo = a['repo']
    if not repo:
        if os.path.lexists('.git') or git('rev-parse', '--is-inside-work-tree').returncode == 0:
            refuse('binding_mismatch', 'empty project must not contain a git checkout')
        return {'root': os.getcwd(), 'repo': None, 'branch': None}
    info = os.stat('.git', follow_symlinks=False)
    if not stat.S_ISDIR(info.st_mode):
        refuse('binding_mismatch', 'expected a dedicated git checkout, not a linked worktree')
    config = os.open('.git/config', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        read_bytes(config)
    finally:
        os.close(config)
    top = git('rev-parse', '--show-toplevel')
    # Inspect effective URLs, including insteadOf rewrites and pushurl. Merely
    # reading remote.origin.url could authorize publication to another remote.
    origin = git('remote', 'get-url', '--all', 'origin')
    push = git('remote', 'get-url', '--push', '--all', 'origin')
    branch = git('symbolic-ref', '--quiet', '--short', 'HEAD')
    remotes, pushes = origin.stdout.splitlines(), push.stdout.splitlines()
    if top.returncode or top.stdout.strip() != os.getcwd() or origin.returncode or push.returncode or len(remotes) != 1 or len(pushes) != 1:
        refuse('binding_mismatch', 'actual git checkout and origin could not be verified')
    if any((remote_repo(remote) or '').lower() != repo.lower() for remote in remotes + pushes):
        refuse('binding_mismatch', 'actual git fetch or push origin does not match the bound repository')
    actual = branch.stdout.strip() if branch.returncode == 0 else None
    expected = a.get('branch')
    if expected is not None and actual != expected:
        refuse('binding_mismatch', 'actual git branch does not match the session branch')
    return {'root': os.getcwd(), 'repo': repo, 'branch': actual}

def run(q):
    expected = q['root']
    if os.getcwd() != expected or not expected.startswith('/workspace/') or len(expected.split('/')) != 3:
        refuse('unsafe_root', 'Buildr command did not start in the selected checkout')
    root = os.open('.', os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    a, op = q['args'], q['op']
    try:
        if op in ('verify', 'bind_branch'):
            result = verify(root, a if op == 'verify' else {'repo': a['repo']})
            if op == 'bind_branch':
                branch = a['branch']
                if not a['repo'] or not branch or git('check-ref-format', '--branch', branch).returncode:
                    refuse('invalid_branch', 'a valid dedicated session branch is required')
                # Only used immediately after a successful fresh clone. Never
                # reset an existing branch or move an already-bound checkout.
                switched = git('switch', '--no-guess', '-c', branch)
                if switched.returncode:
                    refuse('branch_failed', 'could not create the dedicated session branch')
                result = verify(root, a)
            return result
        if op == 'read':
            path = a['path']
            components(path)
            if path == '.':
                entries = []
                names = sorted(os.listdir(root))
                for name in names[:1000]:
                    if name == '.git':
                        continue
                    info = os.stat(name, dir_fd=root, follow_symlinks=False)
                    entries.append({'name': name, 'directory': stat.S_ISDIR(info.st_mode), 'symlink': stat.S_ISLNK(info.st_mode)})
                return {'path': path, 'entries': entries, 'truncated': len(names) > 1000}
            data, info = read_at(root, path)
            lines = text(data).splitlines(keepends=True)
            offset, limit = a.get('offset', 1), a.get('limit', 200)
            selected = ''.join(lines[offset - 1:offset - 1 + limit])
            return {'path': path, 'sha256': hashlib.sha256(data).hexdigest(), 'size': len(data), 'offset': offset, 'content': selected[:MAX_TEXT], 'truncated': len(selected) > MAX_TEXT or offset - 1 + limit < len(lines)}
        if op in ('write', 'edit'):
            path = a['path']
            components(path)
            # Lock is stable across atomic renames and shared by helper invocations.
            tag = hashlib.sha256((expected + '/' + path).encode()).hexdigest()
            lock = os.open('/tmp/starkbot-edit-' + tag, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
            temp = None
            pfd = None
            try:
                lock_info = os.fstat(lock)
                if not stat.S_ISREG(lock_info.st_mode) or lock_info.st_uid != os.geteuid() or lock_info.st_nlink != 1:
                    refuse('unsafe_lock', 'edit lock is not a regular private lock file')
                deadline = time.monotonic() + 5
                while True:
                    try:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        break
                    except BlockingIOError:
                        if time.monotonic() >= deadline:
                            refuse('edit_locked', 'another edit holds this file lock; try again later')
                        time.sleep(0.05)
                pfd, name = parent(root, path)
                try:
                    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=pfd)
                except FileNotFoundError:
                    original, info = None, None
                else:
                    try:
                        original, info = read_bytes(fd)
                    finally:
                        os.close(fd)
                actual = 'missing' if original is None else hashlib.sha256(original).hexdigest()
                if a.get('expected_sha256', 'missing') != actual:
                    refuse('stale_edit', 'content changed; read again and supply the current sha256')
                if op == 'edit':
                    if original is None:
                        refuse('not_found', 'edit target does not exist')
                    content = text(original)
                    old = a['old']
                    if not old or content.count(old) != 1:
                        refuse('ambiguous_edit', 'old text must occur exactly once')
                    updated = content.replace(old, a['new'], 1).encode('utf-8')
                else:
                    updated = a['content'].encode('utf-8')
                if len(updated) > MAX_FILE:
                    refuse('file_too_large', 'write exceeds 8 MiB')
                # A random O_EXCL sibling followed by rename is atomic on this filesystem.
                temp = '.starkbot-' + os.urandom(16).hex()
                fd = os.open(temp, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, stat.S_IMODE(info.st_mode) if info else 0o644, dir_fd=pfd)
                try:
                    with os.fdopen(fd, 'wb') as stream:
                        stream.write(updated)
                        stream.flush()
                        os.fsync(stream.fileno())
                    # Detect non-cooperating writers before replacement as well.
                    try:
                        latest, latest_info = read_at(root, path)
                        latest_hash = hashlib.sha256(latest).hexdigest()
                    except FileNotFoundError:
                        latest_hash = 'missing'
                    if latest_hash != actual:
                        refuse('stale_edit', 'content changed while preparing the edit')
                    os.replace(temp, name, src_dir_fd=pfd, dst_dir_fd=pfd)
                    temp = None
                    os.fsync(pfd)
                finally:
                    if temp is not None:
                        os.unlink(temp, dir_fd=pfd)
                return {'path': path, 'sha256': hashlib.sha256(updated).hexdigest(), 'bytes': len(updated)}
            finally:
                if pfd is not None:
                    os.close(pfd)
                os.close(lock)
        if op == 'glob':
            pattern = a.get('pattern', '**/*')
            components(pattern)
            results = []
            scan = {'truncated': False}
            for path in walk(root, '.', scan):
                if fnmatch.fnmatchcase(path, pattern) or (pattern.startswith('**/') and fnmatch.fnmatchcase(path, pattern[3:])):
                    results.append(path)
                    if len(results) >= a.get('limit', 200):
                        return {'paths': results, 'truncated': True}
            return {'paths': results, 'truncated': scan['truncated'], 'scan_limit': 20000}
        if op == 'grep':
            pattern, start = a['pattern'], a.get('path', '.')
            components(start)
            if a.get('literal', True) is not True:
                refuse('invalid_argument', 'grep accepts literal patterns only')
            results, scanned, used = [], 0, 0
            scan = {'truncated': False}
            # Path may name one file or a directory.
            try:
                data, _ = read_at(root, start)
                paths = [start]
            except (IsADirectoryError, Refusal) as e:
                if isinstance(e, Refusal) and e.code not in ('not_file', 'unsafe_path'):
                    raise
                paths = walk(root, start, scan)
            for path in paths:
                try:
                    data, _ = read_at(root, path)
                    content = text(data)
                except (Refusal, OSError):
                    continue
                scanned += len(data)
                if scanned > 32 * 1024 * 1024:
                    return {'matches': results, 'truncated': True}
                for number, line in enumerate(content.splitlines(), 1):
                    if pattern in line:
                        value = {'path': path, 'line': number, 'text': line[:1000]}
                        used += len(json.dumps(value))
                        if used > MAX_TEXT or len(results) >= a.get('limit', 100):
                            return {'matches': results, 'truncated': True}
                        results.append(value)
            return {'matches': results, 'truncated': scan['truncated'], 'scan_bytes': scanned}
        refuse('unknown_operation', 'unsupported helper operation')
    finally:
        os.close(root)

def main():
    try:
        q = json.loads(base64.b64decode(sys.argv[1], validate=True))
        result = {'ok': True, 'data': run(q)}
    except Refusal as e:
        result = {'ok': False, 'code': e.code, 'error': e.message}
    except OSError as e:
        result = {'ok': False, 'code': 'filesystem_error', 'error': str(e)}
    except Exception as e:
        result = {'ok': False, 'code': 'helper_error', 'error': str(e)}
    output = json.dumps(result, ensure_ascii=True)
    if len(output) > 64000:
        output = json.dumps({'ok': False, 'code': 'output_limit', 'error': 'result exceeded 64 KB; narrow the request'})
    print(output)

if __name__ == '__main__':
    main()
