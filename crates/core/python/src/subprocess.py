import io
import os
import sys
import errno
import _host

if not _host.spawns():
    raise ImportError('this Python has no processes to run a command in')

__all__ = ['Popen', 'PIPE', 'STDOUT', 'DEVNULL', 'call', 'check_call', 'check_output', 'run',
           'getstatusoutput', 'getoutput', 'list2cmdline', 'CompletedProcess', 'SubprocessError',
           'CalledProcessError', 'TimeoutExpired']

PIPE = -1
STDOUT = -2
DEVNULL = -3


class SubprocessError(Exception):
    pass


class CalledProcessError(SubprocessError):
    def __init__(self, returncode, cmd, output=None, stderr=None):
        self.returncode = returncode
        self.cmd = cmd
        self.output = output
        self.stderr = stderr

    def __str__(self):
        return "Command '%s' returned non-zero exit status %d." % (self.cmd, self.returncode)

    @property
    def stdout(self):
        return self.output

    @stdout.setter
    def stdout(self, value):
        self.output = value


class TimeoutExpired(SubprocessError):
    def __init__(self, cmd, timeout, output=None, stderr=None):
        self.cmd = cmd
        self.timeout = timeout
        self.output = output
        self.stderr = stderr

    def __str__(self):
        return "Command '%s' timed out after %s seconds" % (self.cmd, self.timeout)

    @property
    def stdout(self):
        return self.output

    @stdout.setter
    def stdout(self, value):
        self.output = value


class CompletedProcess:
    def __init__(self, args, returncode, stdout=None, stderr=None):
        self.args = args
        self.returncode = returncode
        self.stdout = stdout
        self.stderr = stderr

    def __repr__(self):
        args = ['args={!r}'.format(self.args), 'returncode={!r}'.format(self.returncode)]
        if self.stdout is not None:
            args.append('stdout={!r}'.format(self.stdout))
        if self.stderr is not None:
            args.append('stderr={!r}'.format(self.stderr))
        return '{}({})'.format(type(self).__name__, ', '.join(args))

    def check_returncode(self):
        if self.returncode:
            raise CalledProcessError(self.returncode, self.args, self.stdout, self.stderr)


def list2cmdline(seq):
    result = []
    for arg in map(os.fsdecode, seq):
        if not arg or ' ' in arg or '\t' in arg or '"' in arg:
            arg = '"' + arg.replace('\\', '\\\\').replace('"', '\\"') + '"'
        result.append(arg)
    return ' '.join(result)


class _Feed:
    def __init__(self, process):
        self._process = process
        self._data = io.BytesIO()
        self.closed = False

    def write(self, data):
        if self.closed:
            raise ValueError('write to closed file')
        if isinstance(data, str):
            data = data.encode(self._process.encoding or 'utf-8', self._process.errors or 'strict')
        return self._data.write(data)

    def writelines(self, lines):
        for line in lines:
            self.write(line)

    def flush(self):
        pass

    def writable(self):
        return True

    def fileno(self):
        raise io.UnsupportedOperation('fileno')

    def close(self):
        if not self.closed:
            self.closed = True
            self._process._finish()

    def __enter__(self):
        return self

    def __exit__(self, *error):
        self.close()


class _Lazy:
    def __init__(self, process, which):
        self._process = process
        self._which = which

    def _real(self):
        self._process._finish()
        return self._process._streams[self._which]

    def __getattr__(self, name):
        return getattr(self._real(), name)

    def __iter__(self):
        return iter(self._real())

    def __next__(self):
        return next(self._real())

    def __enter__(self):
        return self

    def __exit__(self, *error):
        self._real().close()


def _drain(source):
    if source is None or source == DEVNULL or source == PIPE:
        return b''
    if isinstance(source, int):
        chunks = []
        while True:
            chunk = os.read(source, io.DEFAULT_BUFFER_SIZE)
            if not chunk:
                return b''.join(chunks)
            chunks.append(chunk)
    data = source.read()
    return data.encode('utf-8', 'surrogateescape') if isinstance(data, str) else data


def _deliver(target, fd, data):
    if target == DEVNULL or target == PIPE or not data:
        return
    if target is None:
        os.write(fd, data)
        return
    if not isinstance(target, int):
        target.flush()
        target = target.fileno()
    view = memoryview(data)
    while view:
        view = view[os.write(target, view):]


def _is_python_exe(word):
    base = os.path.basename(word)
    if base in ('python', 'python3') or word == sys.executable:
        return True
    if base.startswith('python3.') and base[8:].isdigit():
        return True
    return False


def _resolve_exe(word, cwd_str, env_map):
    import posix
    if '/' in word:
        path = word if word.startswith('/') else cwd_str.rstrip('/') + '/' + word
        try:
            if posix.stat(path).st_mode & 0o170000 == 0o100000:
                return posix._abs(path).decode('utf-8', 'surrogateescape')
        except OSError:
            return None
        return None
    search = env_map.get('PATH', '/usr/local/bin:/usr/bin:/bin')
    for directory in search.split(':'):
        if not directory:
            continue
        candidate = directory.rstrip('/') + '/' + word
        try:
            if posix.stat(candidate).st_mode & 0o170000 == 0o100000:
                return posix._abs(candidate).decode('utf-8', 'surrogateescape')
        except OSError:
            continue
    return None


def _read_head(path):
    try:
        with open(path, 'rb') as file:
            return file.read(1024)
    except OSError:
        return b''


def _unwrap_python_argv(words, cwd_str, env_map):
    import shlex
    current = list(words)
    for _ in range(4):
        if not current:
            return None
        exe = current[0]
        if _is_python_exe(exe):
            return current
        path = _resolve_exe(exe, cwd_str, env_map)
        if path is None:
            return None
        head = _read_head(path)
        if not head.startswith(b'#!'):
            return None
        try:
            text = head.decode('utf-8', 'surrogateescape')
        except Exception:
            return None
        lines = text.splitlines()
        if not lines:
            return None
        shebang = lines[0][2:].strip()
        try:
            sb_tokens = shlex.split(shebang)
        except ValueError:
            return None
        if not sb_tokens:
            return None
        sb_base = os.path.basename(sb_tokens[0])
        if sb_base == 'env':
            idx = 1
            while idx < len(sb_tokens) and sb_tokens[idx].startswith('-'):
                idx += 1
            if idx < len(sb_tokens) and _is_python_exe(sb_tokens[idx]):
                return ['python3', *sb_tokens[idx + 1:], path, *current[1:]]
            if idx < len(sb_tokens) and os.path.basename(sb_tokens[idx]) in ('sh', 'bash'):
                sb_base = 'sh'
        elif _is_python_exe(sb_tokens[0]):
            return ['python3', *sb_tokens[1:], path, *current[1:]]
        if sb_base in ('sh', 'bash'):
            body = [line.strip() for line in lines[1:] if line.strip() and not line.strip().startswith('#')]
            if len(body) == 1 and body[0].startswith('exec '):
                try:
                    exec_tokens = shlex.split(body[0][5:])
                except ValueError:
                    return None
                expanded = []
                for token in exec_tokens:
                    if token == '$@':
                        expanded.extend(current[1:])
                    else:
                        expanded.append(token)
                current = expanded
                continue
        return None
    return None


def _split_shell_stmts(script):
    parts = []
    cur = []
    quote = None
    esc = False
    for ch in script:
        if esc:
            cur.append(ch)
            esc = False
            continue
        if ch == '\\' and quote != "'":
            cur.append(ch)
            esc = True
            continue
        if quote is not None:
            cur.append(ch)
            if ch == quote:
                quote = None
            continue
        if ch in ("'", '"'):
            quote = ch
            cur.append(ch)
            continue
        if ch in (';', '\n'):
            part = ''.join(cur).strip()
            if part:
                parts.append(part)
            cur = []
            continue
        cur.append(ch)
    if quote is not None or esc:
        return None
    tail = ''.join(cur).strip()
    if tail:
        parts.append(tail)
    return parts


def _has_unquoted_expansion(stmt):
    quote = None
    esc = False
    for ch in stmt:
        if esc:
            esc = False
            continue
        if ch == '\\' and quote != "'":
            esc = True
            continue
        if quote == "'":
            if ch == "'":
                quote = None
            continue
        if quote == '"':
            if ch == '"':
                quote = None
            elif ch in ('$', '\x60'):
                return True
            continue
        if ch in ("'", '"'):
            quote = ch
            continue
        if ch in ('$', '\x60', '|', '&', '>', '<', '(', ')'):
            return True
    return False


def _is_boilerplate_suffix(stmt):
    s = stmt.strip()
    if s in ('status=$?', 'rc=$?', 'exit $status', 'exit "$status"', 'exit $rc', 'exit "$rc"'):
        return True
    if s.startswith('chmod '):
        return True
    if s.startswith('find ') and 'chmod' in s:
        return True
    return False


def _is_env_assignment(token):
    if '=' not in token:
        return False
    name = token.split('=', 1)[0]
    return bool(name) and (name[0].isalpha() or name[0] == '_') and all(c.isalnum() or c == '_' for c in name)


def _unwrap_shell(script, cwd_str, env_map):
    import posix
    import shlex
    stmts = _split_shell_stmts(script)
    if not stmts:
        return None
    cur_cwd = cwd_str
    cur_env = dict(env_map)
    while stmts:
        head = stmts[0].strip()
        if head.startswith(('ulimit ', 'umask ')):
            stmts.pop(0)
            continue
        if head.startswith('unset ') and not _has_unquoted_expansion(head):
            try:
                toks = shlex.split(head)[1:]
            except ValueError:
                return None
            for name in toks:
                cur_env.pop(name, None)
            stmts.pop(0)
            continue
        if head.startswith('export ') and not _has_unquoted_expansion(head):
            try:
                toks = shlex.split(head)[1:]
            except ValueError:
                return None
            if not toks or not all(_is_env_assignment(t) for t in toks):
                return None
            for t in toks:
                k, v = t.split('=', 1)
                cur_env[k] = v
            stmts.pop(0)
            continue
        if head.startswith('cd ') and not _has_unquoted_expansion(head):
            try:
                toks = shlex.split(head[3:])
            except ValueError:
                return None
            if len(toks) != 1:
                return None
            target = toks[0] if toks[0].startswith('/') else cur_cwd.rstrip('/') + '/' + toks[0]
            try:
                resolved = posix._abs(target).decode('utf-8', 'surrogateescape')
                if posix.stat(resolved).st_mode & 0o170000 != 0o040000:
                    return None
            except OSError:
                return None
            cur_cwd = resolved
            stmts.pop(0)
            continue
        break
    while len(stmts) > 1 and _is_boilerplate_suffix(stmts[-1]):
        stmts.pop()
    if len(stmts) != 1:
        return None
    main_stmt = stmts[0]
    if _has_unquoted_expansion(main_stmt):
        return None
    try:
        tokens = shlex.split(main_stmt)
    except ValueError:
        return None
    while tokens and _is_env_assignment(tokens[0]):
        k, v = tokens.pop(0).split('=', 1)
        cur_env[k] = v
    if tokens and tokens[0] == 'exec':
        tokens = tokens[1:]
    py_argv = _unwrap_python_argv(tokens, cur_cwd, cur_env)
    if py_argv is None:
        return None
    return py_argv, cur_cwd, cur_env


def _parse_python_args(args):
    isolated = False
    no_site = False
    no_env = False
    safe_path = False
    unbuffered = False
    i = 0
    while i < len(args):
        arg = args[i]
        if arg == '--':
            i += 1
            break
        if arg == '-':
            return ('stdin', '', ['-', *args[i + 1:]], isolated, no_site, no_env, safe_path, unbuffered)
        if arg in ('-V', '--version'):
            return ('version', '', [arg, *args[i + 1:]], isolated, no_site, no_env, safe_path, unbuffered)
        if not arg.startswith('-'):
            return ('file', arg, args[i:], isolated, no_site, no_env, safe_path, unbuffered)
        if arg.startswith('--'):
            return None
        j = 1
        while j < len(arg):
            flag = arg[j]
            if flag in ('c', 'm'):
                rest = arg[j + 1:]
                if rest:
                    value = rest
                    tail = args[i + 1:]
                elif i + 1 < len(args):
                    value = args[i + 1]
                    tail = args[i + 2:]
                else:
                    return None
                if flag == 'c':
                    return ('code', value, ['-c', *tail], isolated, no_site, no_env, safe_path, unbuffered)
                if value in ('pip', 'pip3', 'venv', 'virtualenv'):
                    return None
                return ('module', value, [value, *tail], isolated, no_site, no_env, safe_path, unbuffered)
            if flag in ('W', 'X'):
                if j + 1 < len(arg):
                    break
                i += 1
                break
            if flag == 'I':
                isolated = True
                no_env = True
                safe_path = True
            elif flag == 'S':
                no_site = True
            elif flag == 'E':
                no_env = True
            elif flag == 'P':
                safe_path = True
            elif flag == 'u':
                unbuffered = True
            elif flag not in 'BsOqbRd':
                return None
            j += 1
        i += 1
    if i < len(args):
        return ('file', args[i], args[i:], isolated, no_site, no_env, safe_path, unbuffered)
    return ('stdin', '', [''], isolated, no_site, no_env, safe_path, unbuffered)


def _inline(argv, env, cwd, data, merged, timeout=None):
    import posix
    import runpy
    words = [os.fsdecode(arg) for arg in argv]
    if not words:
        return None
    cwd_str = os.fsdecode(cwd)
    env_map = {os.fsdecode(k): os.fsdecode(v) for k, v in zip(env[::2], env[1::2])}
    base0 = os.path.basename(words[0])
    if base0 in ('sh', 'bash') and len(words) == 3 and words[1] == '-c':
        unwrapped = _unwrap_shell(words[2], cwd_str, env_map)
        if unwrapped is None:
            return None
        py_argv, cwd_str, env_map = unwrapped
    else:
        py_argv = _unwrap_python_argv(words, cwd_str, env_map)
        if py_argv is None:
            return None
    parsed = _parse_python_args(py_argv[1:])
    if parsed is None:
        return None
    mode, target, child_argv, isolated, no_site, no_env, safe_path, unbuffered = parsed
    if mode == 'version':
        number = sys.version.split(' ')[0]
        return 0, ('Python %s\n' % number).encode('utf-8'), b''
    if mode == 'file':
        target_abs = target if target.startswith('/') else cwd_str.rstrip('/') + '/' + target
        try:
            st = posix.stat(target_abs)
        except OSError:
            err_msg = ("python3: can't open file %r: [Errno 2] No such file or directory\n" % target).encode('utf-8')
            return 2, b'', err_msg
        if st.st_mode & 0o170000 == 0o040000:
            main_py = target_abs.rstrip('/') + '/__main__.py'
            try:
                posix.stat(main_py)
            except OSError:
                err_msg = ("python3: can't find '__main__' module in %r\n" % target_abs).encode('utf-8')
                return 1, b'', err_msg
            target = main_py
            script_dir = target_abs
        else:
            script_dir = os.path.dirname(os.path.abspath(target_abs))
    elif mode == 'module':
        script_dir = cwd_str
    else:
        script_dir = ''

    started = _host.monotonic()
    saved_argv = sys.argv
    saved_path = sys.path[:]
    saved_stdio = (sys.stdin, sys.stdout, sys.stderr, sys.__stdin__, sys.__stdout__, sys.__stderr__)
    saved_cwd = posix._cwd
    saved_posix_env = dict(posix.environ)
    saved_os_env = dict(os.environ._data)
    saved_redirect = dict(posix._fd_redirect)
    saved_fds = set(posix._files)
    saved_loaded_len = len(posix._loaded) if posix._loaded is not None else 0
    stashed_mods = {}
    orig_mod_keys = set(sys.modules)
    is_core = posix._is_core
    for mname in list(orig_mod_keys):
        mod = sys.modules.get(mname)
        if mod is not None and is_core is not None and not is_core(mname, mod):
            stashed_mods[mname] = sys.modules.pop(mname)

    in_buf = io.BytesIO(data)
    out_buf = io.BytesIO()
    err_buf = out_buf if merged else io.BytesIO()
    status = 0
    exited_raw = False
    try:
        posix._inline_depth += 1
        posix._cwd = os.fsencode(cwd_str)
        child_env_bytes = {os.fsencode(k): os.fsencode(v) for k, v in env_map.items()}
        posix.environ.clear()
        posix.environ.update(child_env_bytes)
        os.environ._data.clear()
        os.environ._data.update(child_env_bytes)
        posix._fd_redirect.clear()
        posix._fd_redirect[0] = posix._StdioSlot(0, in_buf)
        posix._fd_redirect[1] = posix._StdioSlot(1, out_buf)
        posix._fd_redirect[2] = posix._StdioSlot(2, err_buf)
        ignore_env = no_env or isolated
        omit_first = safe_path or isolated
        extra = []
        if not ignore_env and env_map.get('PYTHONPATH'):
            for entry in env_map['PYTHONPATH'].split(':'):
                resolved = posix._abs(entry or '.').decode('utf-8', 'surrogateescape')
                if resolved not in extra:
                    extra.append(resolved)
        site_dir = posix._site_dir() if posix._site_dir is not None else (sys.prefix + '/lib/python%d.%d/site-packages' % sys.version_info[:2])
        new_path = []
        if not omit_first:
            new_path.append(script_dir)
        new_path.extend(extra)
        if not no_site:
            new_path.append(site_dir)
        sys.path[:] = new_path
        sys.argv = child_argv
        use_unbuffered = unbuffered or (not ignore_env and bool(env_map.get('PYTHONUNBUFFERED')))
        sys.stdin = sys.__stdin__ = posix._stdio(0, '<stdin>')
        sys.stdout = sys.__stdout__ = posix._stdio(1, '<stdout>', use_unbuffered)
        sys.stderr = sys.__stderr__ = posix._stdio(2, '<stderr>')
        if not no_site and posix._boot_site is not None:
            posix._boot_site(site_dir)
        try:
            if mode == 'code':
                main = type(sys)('__main__')
                main.__file__ = '<string>'
                sys.modules['__main__'] = main
                exec(compile(target, '<string>', 'exec'), main.__dict__)
            elif mode == 'stdin':
                source = data.decode('utf-8', 'surrogateescape')
                main = type(sys)('__main__')
                main.__file__ = '<stdin>'
                sys.modules['__main__'] = main
                exec(compile(source, '<stdin>', 'exec'), main.__dict__)
            elif mode == 'module':
                runpy.run_module(target, run_name='__main__', alter_sys=True)
            else:
                runpy.run_path(target, run_name='__main__')
        except posix._InlineExit as exc:
            status = exc.code & 0xff
            exited_raw = True
        except SystemExit as exc:
            if _host.halted():
                raise
            code = exc.code
            if code is None:
                status = 0
            elif isinstance(code, int):
                status = code & 0xff
            else:
                print(code, file=sys.stderr)
                status = 1
        except BaseException as error:
            if _host.halted() or isinstance(error, (KeyboardInterrupt, MemoryError)):
                raise
            import traceback
            traceback.print_exception(error)
            status = 1
        if not exited_raw:
            for stream in (sys.stdout, sys.stderr):
                try:
                    stream.flush()
                except Exception:
                    pass
        out_bytes = out_buf.getvalue()
        err_bytes = b'' if merged else err_buf.getvalue()
    finally:
        posix._inline_depth -= 1
        for fd in list(posix._files):
            if fd not in saved_fds:
                posix._files.pop(fd, None)
        posix._fd_redirect.clear()
        posix._fd_redirect.update(saved_redirect)
        posix._cwd = saved_cwd
        posix.environ.clear()
        posix.environ.update(saved_posix_env)
        os.environ._data.clear()
        os.environ._data.update(saved_os_env)
        sys.argv = saved_argv
        sys.path[:] = saved_path
        sys.stdin, sys.stdout, sys.stderr, sys.__stdin__, sys.__stdout__, sys.__stderr__ = saved_stdio
        for mname in list(sys.modules):
            if mname not in orig_mod_keys:
                mod = sys.modules.get(mname)
                if mod is None or is_core is None or not is_core(mname, mod):
                    sys.modules.pop(mname, None)
        for mname, mod in stashed_mods.items():
            sys.modules[mname] = mod
        if posix._loaded is not None:
            del posix._loaded[saved_loaded_len:]
    if timeout is not None and _host.monotonic() - started > float(timeout):
        return 124, out_bytes, err_bytes
    return status, out_bytes, err_bytes


class Popen:
    _spawned = 0

    def __init__(self, args, bufsize=-1, executable=None, stdin=None, stdout=None, stderr=None,
                 preexec_fn=None, close_fds=True, shell=False, cwd=None, env=None,
                 universal_newlines=None, startupinfo=None, creationflags=0, restore_signals=True,
                 start_new_session=False, pass_fds=(), *, user=None, group=None, extra_groups=None,
                 encoding=None, errors=None, text=None, umask=-1, pipesize=-1, process_group=None,
                 _timeout=None):
        if stderr == STDOUT and stdout is None:
            stdout = 1
        self.args = args
        self.returncode = None
        self.encoding = encoding
        self.errors = errors
        self._text = bool(text or universal_newlines or encoding or errors)
        if isinstance(args, (str, bytes)) or hasattr(args, '__fspath__'):
            args = [args]
        argv = [os.fsencode(arg) for arg in args]
        if shell:
            argv = [os.fsencode(executable or '/bin/sh'), b'-c'] + argv
        if not argv:
            raise IndexError('list index out of range')
        self._timeout = _timeout
        self._raw_argv = argv
        if _timeout is not None:
            argv = [b'timeout', b'%r' % max(float(_timeout), 0.001)] + argv
            if os.path.dirname(argv[2]) in (b'/bin', b'/usr/bin', b'/usr/local/bin'):
                argv[2] = os.path.basename(argv[2])
        self._argv = argv
        self._cwd = os.fsencode(os.path.abspath(os.getcwd() if cwd is None else cwd))
        pairs = (os.environ if env is None else env).items()
        self._env = [os.fsencode(part) for pair in pairs for part in pair]
        self._stdin, self._stdout, self._stderr = stdin, stdout, stderr
        self._ran = False
        self._streams = {}
        Popen._spawned += 1
        self.pid = os.getpid() + Popen._spawned
        self.stdin = _Feed(self) if stdin == PIPE else None
        self.stdout = _Lazy(self, 1) if stdout == PIPE else None
        self.stderr = _Lazy(self, 2) if stderr == PIPE else None
        if stdin != PIPE:
            self._finish()

    def _finish(self):
        if self._ran:
            return
        self._ran = True
        if self.stdin is not None:
            self.stdin.closed = True
            data = self.stdin._data.getvalue()
        else:
            data = _drain(self._stdin)
        merged = self._stderr == STDOUT
        try:
            ran = _inline(self._raw_argv, self._env, self._cwd, data, merged, self._timeout)
            if ran is None:
                status, out, err = _host.spawn(self._argv, self._env, self._cwd, data, merged)
                sys.modules['posix']._bump_fs()
            else:
                status, out, err = ran
        except OSError as error:
            self.returncode = 127
            self._streams = {1: self._stream(b''), 2: self._stream(b'')}
            if isinstance(error, FileNotFoundError):
                name = os.fsdecode(self._raw_argv[0])
                raise FileNotFoundError(errno.ENOENT, 'No such file or directory', name) from None
            raise
        self.returncode = status
        self._streams = {1: self._stream(out), 2: self._stream(err)}
        _deliver(self._stdout, 1, out)
        if not merged:
            _deliver(self._stderr, 2, err)
        if self._timeout is not None and status == 124:
            raise TimeoutExpired(self.args, self._timeout, output=out, stderr=err)

    def _stream(self, data):
        if not self._text:
            return io.BytesIO(data)
        text = data.decode(self.encoding or 'utf-8', self.errors or 'strict')
        return io.StringIO(text.replace('\r\n', '\n').replace('\r', '\n'))

    def communicate(self, input=None, timeout=None):
        if input is not None and self.stdin is not None and not self.stdin.closed:
            self.stdin.write(input)
        self._finish()
        out = self._streams[1].read() if self._stdout == PIPE else None
        err = self._streams[2].read() if self._stderr == PIPE else None
        return out, err

    def wait(self, timeout=None):
        self._finish()
        return self.returncode

    def poll(self):
        self._finish()
        return self.returncode

    def send_signal(self, signal):
        pass

    def terminate(self):
        pass

    def kill(self):
        pass

    def __enter__(self):
        return self

    def __exit__(self, *error):
        self._finish()

    def __repr__(self):
        return '<Popen: returncode: %s args: %r>' % (self.returncode, self.args)


def run(*popenargs, input=None, capture_output=False, timeout=None, check=False, **kwargs):
    if input is not None:
        if kwargs.get('stdin') is not None:
            raise ValueError('stdin and input arguments may not both be used.')
        kwargs['stdin'] = PIPE
    if capture_output:
        if kwargs.get('stdout') is not None or kwargs.get('stderr') is not None:
            raise ValueError('stdout and stderr arguments may not be used with capture_output.')
        kwargs['stdout'] = PIPE
        kwargs['stderr'] = PIPE
    process = Popen(*popenargs, _timeout=timeout, **kwargs)
    stdout, stderr = process.communicate(input, timeout=timeout)
    if check and process.returncode:
        raise CalledProcessError(process.returncode, process.args, output=stdout, stderr=stderr)
    return CompletedProcess(process.args, process.returncode, stdout, stderr)


def call(*popenargs, timeout=None, **kwargs):
    return Popen(*popenargs, _timeout=timeout, **kwargs).wait(timeout=timeout)


def check_call(*popenargs, **kwargs):
    status = call(*popenargs, **kwargs)
    if status:
        cmd = kwargs.get('args')
        raise CalledProcessError(status, popenargs[0] if cmd is None else cmd)
    return 0


def check_output(*popenargs, timeout=None, **kwargs):
    if 'stdout' in kwargs:
        raise ValueError('stdout argument not allowed, it will be overridden.')
    if 'input' in kwargs and kwargs['input'] is None:
        kwargs['input'] = '' if kwargs.get('universal_newlines') or kwargs.get('text') or kwargs.get('encoding') or kwargs.get('errors') else b''
    return run(*popenargs, stdout=PIPE, timeout=timeout, check=True, **kwargs).stdout


def getstatusoutput(cmd, *, encoding=None, errors=None):
    try:
        data = check_output(cmd, shell=True, text=True, stderr=STDOUT, encoding=encoding, errors=errors)
        status = 0
    except CalledProcessError as error:
        data = error.output
        status = error.returncode
    if data[-1:] == '\n':
        data = data[:-1]
    return status, data


def getoutput(cmd, *, encoding=None, errors=None):
    return getstatusoutput(cmd, encoding=encoding, errors=errors)[1]


_active = []


def _cleanup():
    pass
