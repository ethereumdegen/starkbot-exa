# Executed only inside the bound Buildr project. Input is base64 JSON, never shell text.
import base64, fcntl, fnmatch, hashlib, json, os, stat, subprocess, sys, tempfile, time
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

def git(*args, input=None):
    # Hooks, fsmonitor, pagers, and repository Python modules must never execute
    # while verifying a binding or servicing a read-only task.
    env = {'PATH': '/usr/bin:/bin', 'GIT_CONFIG_NOSYSTEM': '1',
           'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_OPTIONAL_LOCKS': '0',
           'GIT_TERMINAL_PROMPT': '0'}
    return subprocess.run(['/usr/bin/git', '--no-optional-locks', '--no-pager',
                           '-c', 'core.fsmonitor=false', '-c', 'core.hooksPath=/dev/null',
                           *args], env=env, input=input, capture_output=True,
                          text=not isinstance(input, bytes), timeout=10)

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
            refuse('binding_mismatch', 'an unpublished checkout must not contain git metadata')
        return {'root': os.getcwd(), 'repo': None, 'branch': None}
    info = os.stat('.git', follow_symlinks=False)
    if not stat.S_ISDIR(info.st_mode):
        refuse('binding_mismatch', 'expected a standalone git checkout, not a linked worktree')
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
    return {'root': os.getcwd(), 'repo': repo, 'branch': actual, 'head': head_commit()}

def head_commit():
    # Commit metadata is untrusted repository text; bounded and never executed.
    head = git('-c', 'log.showSignature=false', 'log', '-1', '--no-decorate', '--format=%H%x00%s%x00%an <%ae>%x00%aI')
    fields = head.stdout.rstrip('\n').split('\0')
    if head.returncode or len(fields) != 4:
        return None
    return {'sha': fields[0], 'subject': fields[1][:1000], 'author': fields[2][:300], 'date': fields[3]}

def working_tree_clean():
    status = git('status', '--porcelain=v1', '--untracked-files=normal')
    if status.returncode:
        refuse('status_failed', 'could not inspect the working tree')
    return status.stdout == ''

def tree_state(root, a):
    # Read-only view of a shared checkout for its working-tree lease. Branch names are
    # untrusted repository text; the caller bounds them before any use.
    result = verify(root, {'repo': a['repo']})
    heads = git('for-each-ref', '--format=%(refname:short)', 'refs/heads/')
    local = [name for name in heads.stdout.splitlines() if not name.startswith('starkbot/')] if heads.returncode == 0 else []
    result['clean'] = working_tree_clean()
    result['default_branch'] = local[0] if len(local) == 1 else None
    return result

def changes_state(root, a):
    # Read-only inventory of a checkout's uncommitted changes for an adoption approval:
    # bounded entries plus a fingerprint over the full status, tracked diff, untracked
    # file contents and HEAD, so any change between request and approval is detected.
    # input=b'' keeps git output as bytes (paths and diffs need not be UTF-8).
    result = verify(root, {'repo': a['repo']})
    status = git('status', '--porcelain=v1', '-z', '--untracked-files=all', input=b'')
    head = git('rev-parse', '--verify', '--quiet', 'HEAD', input=b'')
    diff = git('diff', '--no-ext-diff', '--no-textconv', '--binary', 'HEAD', input=b'')
    if status.returncode or diff.returncode:
        refuse('status_failed', 'could not inspect the working tree')
    digest = hashlib.sha256()
    for label, data in ((b'head', head.stdout), (b'status', status.stdout), (b'diff', diff.stdout)):
        digest.update(label + b'\0' + str(len(data)).encode() + b'\0' + data)
    fields = status.stdout.split(b'\0')
    entries, untracked, index = [], [], 0
    while index < len(fields) and len(fields[index]) > 3:
        code, path = fields[index][:2].decode('ascii', 'replace'), fields[index][3:]
        index += 2 if code[0] in 'RC' else 1
        entries.append({'status': code.strip(), 'path': path.decode('utf-8', 'replace')})
        if code == '??':
            untracked.append(path)
    for path in sorted(untracked):
        info = os.lstat(path)
        digest.update(b'untracked\0' + path + b'\0' + str(info.st_mode).encode() + b'\0')
        if stat.S_ISREG(info.st_mode):
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, 'rb') as handle:
                for chunk in iter(lambda: handle.read(1 << 20), b''):
                    digest.update(chunk)
        elif stat.S_ISLNK(info.st_mode):
            digest.update(os.readlink(path))
    result['base'] = base_relation(a.get('default_branch'))
    result['clean'] = not entries
    result['files'] = entries[:200]
    result['files_total'] = len(entries)
    result['fingerprint'] = digest.hexdigest()
    return result

def valid_branch(branch):
    return isinstance(branch, str) and branch and not branch.startswith('-') \
        and git('check-ref-format', '--branch', branch).returncode == 0

def base_relation(branch):
    # Where HEAD stands relative to origin/<default branch> as of the last fetch:
    # commits HEAD has that the base lacks (ahead) and the reverse (behind).
    if not valid_branch(branch):
        return None
    base = 'refs/remotes/origin/' + branch
    counts = git('rev-list', '--left-right', '--count', base + '...HEAD')
    if counts.returncode:
        return {'base': 'origin/' + branch, 'known': False}
    behind, ahead = (int(n) for n in counts.stdout.split())
    return {'base': 'origin/' + branch, 'known': True, 'ahead': ahead, 'behind': behind}

def sync_base(root, a):
    # Put a clean shared tree on a detached HEAD at origin/<default branch>, freshly
    # fetched by the caller, so a session without its own branch starts from the
    # current base and not from another session's unmerged commits. Called only while
    # the calling session holds the checkout's lease; never discards anything.
    branch = a.get('branch')
    if not a.get('repo') or not valid_branch(branch):
        refuse('invalid_branch', 'a valid default branch is required')
    verify(root, {'repo': a['repo']})
    if not working_tree_clean():
        refuse('dirty_tree', 'the working tree has uncommitted changes')
    base = 'refs/remotes/origin/' + branch
    if git('rev-parse', '--verify', '--quiet', base + '^{commit}').returncode:
        refuse('missing_base', 'origin/' + branch + ' is not known in this checkout')
    if git('switch', '--detach', base).returncode:
        refuse('switch_failed', 'could not check out origin/' + branch)
    result = verify(root, {'repo': a['repo']})
    result['base'] = 'origin/' + branch
    return result

def switch_branch(root, a):
    # Hand a clean shared tree to the next lease holder. Never creates, resets or
    # discards anything: refuses unless the tree is clean and the branch exists.
    branch = a.get('branch')
    if not a.get('repo') or not isinstance(branch, str) or not branch or branch.startswith('-') \
            or git('check-ref-format', '--branch', branch).returncode:
        refuse('invalid_branch', 'a valid existing branch is required')
    verify(root, {'repo': a['repo']})
    if not working_tree_clean():
        refuse('dirty_tree', 'the working tree has uncommitted changes')
    if git('show-ref', '--verify', '--quiet', 'refs/heads/' + branch).returncode:
        refuse('missing_branch', 'the branch does not exist in this checkout')
    if git('switch', '--no-guess', branch).returncode:
        refuse('switch_failed', 'could not switch the checkout')
    return verify(root, {'repo': a['repo'], 'branch': branch})

def candidate_snapshot(root):
    # A temporary Git directory supplies real hierarchical ignore semantics without
    # initializing or inventing a checkout in the candidate source directory.
    with tempfile.TemporaryDirectory(prefix='starkbot-snapshot-') as temporary:
        initialized = git('init', '--bare', '--quiet', temporary)
        if initialized.returncode:
            refuse('snapshot_failed', 'Git could not inspect candidate ignore rules')
        listing = git('--git-dir=' + temporary, '--work-tree=.',
                      'ls-files', '--others', '--exclude-standard', '-z')
        if listing.returncode:
            refuse('snapshot_failed', 'Git could not enumerate candidate source')
        names = sorted(set(listing.stdout.rstrip('\0').split('\0')) - {''})
    files = []
    for name in names:
        if name == '.git' or name.startswith('.git/'):
            continue
        # No omitted files, symlink traversal, nested checkout or truncated manifest.
        components(name)
        if any(part == '.git' for part in name.split('/')):
            refuse('nested_checkout', 'candidate contains nested Git metadata')
        data, info = read_at(root, name)
        files.append({'path': name, 'sha256': hashlib.sha256(data).hexdigest(),
                      'mode': '100755' if info.st_mode & stat.S_IXUSR else '100644'})
        if len(files) > 1000:
            refuse('snapshot_too_large', 'publication snapshot exceeds 1000 files; review ignore rules')
    if not files:
        refuse('empty_source', 'publication requires at least one nonignored source file')
    encoded = json.dumps(files, sort_keys=True, separators=(',', ':')).encode()
    return {'snapshot': hashlib.sha256(encoded).hexdigest(), 'files': files}

def publication_prepare(root, a):
    operation = a['operation_id']
    if len(operation) != 36 or any(c not in '0123456789abcdef-' for c in operation):
        refuse('invalid_operation', 'publication operation must be a UUID')
    branch = a['branch']
    if git('check-ref-format', '--branch', branch).returncode:
        refuse('invalid_branch', 'invalid owned publication branch')
    # Durable journal outside source, so it never becomes an approved source file.
    journal = os.path.join(os.path.dirname(os.path.realpath('.')), '.starkbot-publication-' + operation)
    fd = os.open(journal, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_uid != os.geteuid():
            refuse('unsafe_journal', 'publication journal is not a private regular file')
        fcntl.flock(fd, fcntl.LOCK_EX)
        raw = os.read(fd, MAX_FILE)
        state = json.loads(raw) if raw else None
        identity = {k: a[k] for k in ('operation_id', 'branch', 'expected_snapshot', 'commit_message')}
        if state and state['identity'] != identity:
            refuse('publication_conflict', 'prepared publication does not match approved action')
        if not state:
            verify(root, {'repo': ''})
            if candidate_snapshot(root)['snapshot'] != a['expected_snapshot']:
                refuse('stale_snapshot', 'source changed; inspect a new snapshot and obtain new approval')
            state = {'identity': identity, 'timestamp': str(int(time.time())) + ' +0000'}
            encoded = json.dumps(state).encode()
            os.write(fd, encoded)
            os.fsync(fd)
        if not os.path.lexists('.git'):
            initialized = git('init', '--quiet', '--initial-branch=' + branch)
            if initialized.returncode:
                refuse('prepare_blocked', 'Git initialization did not complete; resume this publication')
        if not stat.S_ISDIR(os.stat('.git', follow_symlinks=False).st_mode):
            refuse('binding_mismatch', 'publication requires standalone Git metadata')
        if git('symbolic-ref', '--quiet', '--short', 'HEAD').stdout.strip() != branch:
            # This journal owns the operation, so an interrupted initialization is finished
            # here. Only metadata holding no refs and no commits qualifies: real history is
            # never reset, reinitialized or retargeted.
            refs = git('for-each-ref', '--count=1', 'refs/')
            # A nonzero status means Git cannot use this metadata at all, which is exactly
            # the interrupted-initialization case. A readable repository qualifies only
            # while it holds no refs and no commits.
            if refs.returncode == 0 and (refs.stdout.strip() or git('rev-parse', '--verify', '--quiet', 'HEAD').stdout.strip()):
                refuse('binding_mismatch', 'prepared branch differs from the owned publication branch')
            if git('init', '--quiet', '--initial-branch=' + branch).returncode:
                refuse('prepare_blocked', 'Git initialization did not complete; resume this publication')
            if git('symbolic-ref', 'HEAD', 'refs/heads/' + branch).returncode:
                refuse('prepare_blocked', 'could not install the owned publication branch; resume this publication')
            if git('symbolic-ref', '--quiet', '--short', 'HEAD').stdout.strip() != branch:
                refuse('binding_mismatch', 'prepared branch differs from the owned publication branch')
        snapshot = candidate_snapshot(root)
        if snapshot['snapshot'] != a['expected_snapshot']:
            refuse('prepared_source_changed', 'prepared source changed; restore approved source before resuming')
        # A deterministic commit object makes an interrupted write recoverable:
        # never stage through filters/hooks or make a second timestamped commit.
        if git('read-tree', '--empty').returncode:
            refuse('prepare_blocked', 'could not initialize the controlled publication index')
        for file in snapshot['files']:
            data, info = read_at(root, file['path'])
            mode = '100755' if info.st_mode & stat.S_IXUSR else '100644'
            if hashlib.sha256(data).hexdigest() != file['sha256'] or mode != file['mode']:
                refuse('prepared_source_changed', 'source changed while preparing the approved commit')
            blob = git('hash-object', '-w', '--stdin', input=data)
            if blob.returncode or git('update-index', '--add', '--cacheinfo',
                                      file['mode'], blob.stdout.decode().strip(), file['path']).returncode:
                refuse('prepare_blocked', 'could not stage the approved source')
        tree = git('write-tree')
        if tree.returncode:
            refuse('prepare_blocked', 'could not write approved source tree')
        env = {'PATH': '/usr/bin:/bin', 'GIT_CONFIG_NOSYSTEM': '1',
               'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_AUTHOR_NAME': 'Starkbot',
               'GIT_AUTHOR_EMAIL': 'starkbot@users.noreply.github.com',
               'GIT_COMMITTER_NAME': 'Starkbot',
               'GIT_COMMITTER_EMAIL': 'starkbot@users.noreply.github.com',
               'GIT_AUTHOR_DATE': state['timestamp'], 'GIT_COMMITTER_DATE': state['timestamp']}
        commit = subprocess.run(['/usr/bin/git', '-c', 'core.hooksPath=/dev/null',
                                 'commit-tree', tree.stdout.strip()],
                                input=a['commit_message'] + '\n', text=True, capture_output=True,
                                env=env, timeout=10)
        if commit.returncode:
            refuse('prepare_blocked', 'could not construct the approved commit')
        sha = commit.stdout.strip()
        head = git('rev-parse', '--verify', 'HEAD')
        if head.returncode == 0 and head.stdout.strip() != sha:
            refuse('binding_mismatch', 'existing history differs; publication never resets history')
        if head.returncode and git('update-ref', 'refs/heads/' + branch, sha, '0' * 40).returncode:
            refuse('prepare_blocked', 'could not install the prepared commit; resume to inspect it')
        return {'expected_head': sha, 'branch': branch, 'snapshot': a['expected_snapshot']}
    finally:
        os.close(fd)

SKILL_ROOTS = ('.starkbot/skills', '.agents/skills', '.claude/skills')
MAX_SKILL_TEXT = 48000

def skill_name_ok(name):
    return isinstance(name, str) and 1 <= len(name) <= 64 and name[0] in 'abcdefghijklmnopqrstuvwxyz0123456789' \
        and all(c in 'abcdefghijklmnopqrstuvwxyz0123456789-' for c in name)

def frontmatter(content):
    # Flat `key: value` YAML subset; quoted scalars are unquoted. Body follows the closing fence.
    lines = content.split('\n')
    if not lines or lines[0].rstrip('\r') != '---':
        return {}, content
    meta = {}
    for index, line in enumerate(lines[1:], 1):
        line = line.rstrip('\r')
        if line == '---':
            return meta, '\n'.join(lines[index + 1:]).lstrip('\n')
        if not line.strip() or line.lstrip().startswith('#') or ':' not in line or line[0] in ' \t':
            continue
        key, value = line.split(':', 1)
        value = value.strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in '"\'':
            value = value[1:-1]
        meta[key.strip()] = value
    return {}, content

def truthy(value):
    return isinstance(value, str) and value.strip().lower() in ('true', 'yes', '1')

def skill_dir(path):
    parts = components(path)
    if len(parts) != 3 or '/'.join(parts[:2]) not in SKILL_ROOTS:
        refuse('unsafe_path', 'skill directory must be one level under a repository skill root')
    return parts

def skills_index(root):
    skills, errors, seen = [], [], set()
    for base in SKILL_ROOTS:
        try:
            pfd, name = parent(root, base)
            try:
                fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=pfd)
            finally:
                os.close(pfd)
        except OSError:
            # Missing roots are skipped; symlinked roots (ELOOP) are never followed.
            continue
        try:
            for entry in sorted(os.listdir(fd))[:500]:
                if entry.startswith('.') or not stat.S_ISDIR(os.stat(entry, dir_fd=fd, follow_symlinks=False).st_mode):
                    continue
                path = base + '/' + entry
                try:
                    meta, _ = frontmatter(text(read_at(root, path + '/SKILL.md')[0]))
                except FileNotFoundError:
                    continue
                except (Refusal, OSError) as e:
                    errors.append({'path': path, 'error': e.message if isinstance(e, Refusal) else str(e)})
                    continue
                skill = meta.get('name') or entry
                description = meta.get('description', '')
                if not skill_name_ok(skill):
                    errors.append({'path': path, 'error': 'name must match [a-z0-9][a-z0-9-]{0,63}'})
                elif not description or len(description) > 1024:
                    errors.append({'path': path, 'error': 'description is required and must be at most 1024 characters'})
                elif skill not in seen:
                    seen.add(skill)
                    skills.append({'name': skill, 'description': description, 'path': path,
                                   'hidden': truthy(meta.get('hide')) or truthy(meta.get('disable-model-invocation'))})
                if len(skills) >= 200:
                    return {'skills': skills, 'errors': errors[:20], 'truncated': True}
        finally:
            os.close(fd)
    return {'skills': skills, 'errors': errors[:20], 'truncated': False}

def skill_read(root, a):
    directory = a['dir']
    skill_dir(directory)
    path = a.get('path') or 'SKILL.md'
    components(path)
    data, _ = read_at(root, directory + '/' + path)
    content = text(data)
    if path == 'SKILL.md':
        _, content = frontmatter(content)
    # Bound the escaped frame, not just characters: the helper output limit is 64 KB.
    limit = min(len(content), MAX_SKILL_TEXT)
    while len(json.dumps(content[:limit])) > 56000:
        limit = limit * 3 // 4
    return {'dir': directory, 'path': path, 'size': len(data), 'content': content[:limit], 'truncated': limit < len(content)}

def edit_lock(expected, path):
    # Stable across atomic renames and shared by helper invocations.
    tag = hashlib.sha256((expected + '/' + path).encode()).hexdigest()
    lock = os.open('/tmp/starkbot-edit-' + tag, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    try:
        lock_info = os.fstat(lock)
        if not stat.S_ISREG(lock_info.st_mode) or lock_info.st_uid != os.geteuid() or lock_info.st_nlink != 1:
            refuse('unsafe_lock', 'edit lock is not a regular private lock file')
        deadline = time.monotonic() + 5
        while True:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                return lock
            except BlockingIOError:
                if time.monotonic() >= deadline:
                    refuse('edit_locked', 'another edit holds this file lock; try again later')
                time.sleep(0.05)
    except BaseException:
        os.close(lock)
        raise

def edit_applied(content, old, new, expected):
    # Exact when feasible: putting `old` back at one occurrence of `new` reproduces the
    # original the edit expected. A deletion, or a `new` occurring too often to try, counts
    # as applied when `new` is present and `old` is gone.
    if new and content.count(new) <= 32:
        start = content.find(new)
        while start != -1:
            original = content[:start] + old + content[start + len(new):]
            if hashlib.sha256(original.encode('utf-8')).hexdigest() == expected:
                return True
            start = content.find(new, start + 1)
        return False
    return new in content and old not in content

def mutation_state(root, expected, a):
    # Read-only check of a write/edit whose outcome Buildr did not confirm: the file holds
    # its result ('applied'), still holds the original it expected ('unapplied'), or neither.
    path = a['path']
    components(path)
    # Waits for an in-flight helper write of this file to finish.
    lock = edit_lock(expected, path)
    try:
        data, _ = read_at(root, path)
    except FileNotFoundError:
        data = None
    finally:
        os.close(lock)
    actual = 'missing' if data is None else hashlib.sha256(data).hexdigest()
    wanted = a.get('expected_sha256', 'missing')
    if data is None:
        applied = False
    elif a['mutation'] == 'write':
        applied = data == a['content'].encode('utf-8')
    else:
        applied = actual != wanted and edit_applied(text(data), a['old'], a['new'], wanted)
    state = 'applied' if applied else 'unapplied' if actual == wanted else 'unknown'
    return {'path': path, 'sha256': actual, 'bytes': None if data is None else len(data), 'state': state}

def run(q):
    expected = q['root']
    if os.getcwd() != expected or not expected.startswith('/workspace/') or len(expected.split('/')) != 3:
        refuse('unsafe_root', 'Buildr command did not start in the selected checkout')
    root = os.open('.', os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    a, op = q['args'], q['op']
    try:
        if op == 'publication_snapshot':
            verify(root, {'repo': ''})
            return candidate_snapshot(root)
        if op == 'publication_prepare':
            return publication_prepare(root, a)
        if op in ('verify', 'bind_branch'):
            result = verify(root, a if op == 'verify' else {'repo': a['repo']})
            if op == 'bind_branch':
                branch = a['branch']
                if not a['repo'] or not branch or git('check-ref-format', '--branch', branch).returncode:
                    refuse('invalid_branch', 'a valid session branch is required')
                # Used by a checkout's first commit in this session: creates the session
                # branch at the current HEAD, never resets or moves an existing branch.
                switched = git('switch', '--no-guess', '-c', branch)
                if switched.returncode:
                    refuse('branch_failed', 'could not create the session branch')
                result = verify(root, a)
            return result
        if op == 'tree':
            return tree_state(root, a)
        if op == 'changes':
            return changes_state(root, a)
        if op == 'switch':
            return switch_branch(root, a)
        if op == 'sync_base':
            return sync_base(root, a)
        if op == 'skills':
            return skills_index(root)
        if op == 'skill_read':
            return skill_read(root, a)
        if op == 'mutation_state':
            return mutation_state(root, expected, a)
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
            lock = edit_lock(expected, path)
            temp = None
            pfd = None
            try:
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
    print('\n__STARKBOT_HELPER_RESULT__' + output)

if __name__ == '__main__':
    main()
