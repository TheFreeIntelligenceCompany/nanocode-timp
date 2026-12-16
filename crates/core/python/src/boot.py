import sys
import _io
import _host
import posix
import builtins
import time
import _frozen_importlib
import _frozen_importlib_external

if getattr(_frozen_importlib_external, '_bootstrap', None) is None:
    _frozen_importlib_external._set_bootstrap_module(_frozen_importlib)
if getattr(_frozen_importlib, '_bootstrap_external', None) is None:
    _frozen_importlib._bootstrap_external = _frozen_importlib_external

sys.builtin_module_names = tuple(sys.builtin_module_names) + ('posix',)


class FileIO(_io._RawIOBase):
    def __init__(self, file, mode='r', closefd=True, opener=None):
        self._fd = -1
        if isinstance(file, float):
            raise TypeError('integer argument expected, got float')
        if not isinstance(mode, str):
            raise TypeError('invalid mode: %r' % (mode,))
        if not set(mode) <= set('xrwab+') or sum(c in 'rwax' for c in mode) != 1 or mode.count('+') > 1:
            raise ValueError('Must have exactly one of create/read/write/append mode and at most one plus')
        plus = '+' in mode
        if 'x' in mode:
            flags = posix.O_EXCL | posix.O_CREAT
        elif 'w' in mode:
            flags = posix.O_CREAT | posix.O_TRUNC
        elif 'a' in mode:
            flags = posix.O_APPEND | posix.O_CREAT
        else:
            flags = 0
        self._readable = 'r' in mode or plus
        self._writable = 'r' not in mode or plus
        flags |= posix.O_RDWR if self._readable and self._writable else posix.O_RDONLY if self._readable else posix.O_WRONLY
        self._mode = ('x' if 'x' in mode else 'r' if 'r' in mode else 'w' if 'w' in mode else 'a') + 'b' + ('+' if plus else '')
        self._closefd = closefd
        self._run = posix._run
        if isinstance(file, int):
            if file < 0:
                raise ValueError('negative file descriptor')
            self._fd = file
        else:
            if not closefd:
                raise ValueError('Cannot use closefd=False with file name')
            if opener is None:
                self._fd = posix.open(file, flags, 0o666)
                is_dir = posix._is_dir(self._fd)
            else:
                self._fd = opener(file, flags)
                is_dir = posix.fstat(self._fd).st_mode & 0o170000 == 0o040000
            if is_dir:
                posix.close(self._fd)
                self._fd = -1
                raise IsADirectoryError(posix._errno.EISDIR, 'Is a directory', file)
        self.name = file

    mode = property(lambda self: self._mode)
    closefd = property(lambda self: self._closefd)

    def _open(self):
        if self._fd < 0 or self._run != posix._run:
            raise ValueError('I/O operation on closed file')
        return self._fd

    def readable(self):
        self._open()
        return self._readable

    def writable(self):
        self._open()
        return self._writable

    def seekable(self):
        fd = self._open()
        if fd < 3:
            entry = posix._fd_redirect.get(fd)
            return entry is not None and isinstance(entry, posix._File)
        entry = posix._files.get(fd)
        return entry is not None and isinstance(entry, posix._File)

    def fileno(self):
        return self._open()

    def isatty(self):
        self._open()
        return False

    def read(self, size=-1):
        if not self._readable:
            raise _io.UnsupportedOperation('File not open for reading')
        if size is None or size < 0:
            return posix._readall(self._open())
        return posix.read(self._open(), size)

    def readall(self):
        return self.read()

    def readinto(self, buffer):
        data = self.read(len(buffer))
        size = len(data)
        buffer[:size] = data
        return size

    def write(self, data):
        if not self._writable:
            raise _io.UnsupportedOperation('File not open for writing')
        if self._run != posix._run:
            return len(data)
        return posix.write(self._open(), data)

    def seek(self, pos, whence=0):
        return posix.lseek(self._open(), pos, whence)

    def tell(self):
        return posix.lseek(self._open(), 0, 1)

    def truncate(self, size=None):
        if size is None:
            size = self.tell()
        posix.ftruncate(self._open(), size)
        return size

    def close(self):
        if self._fd < 0:
            return
        fd, self._fd = self._fd, -1
        try:
            _io._RawIOBase.close(self)
        finally:
            if self._closefd and self._run == posix._run:
                posix.close(fd)

    def __repr__(self):
        return '<_io.FileIO name=%r mode=%r closefd=%r>' % (self.name, self._mode, self._closefd)


def open(file, mode='r', buffering=-1, encoding=None, errors=None, newline=None, closefd=True, opener=None):
    if not isinstance(file, int):
        file = posix.fspath(file)
    if not isinstance(mode, str):
        raise TypeError('open() argument \'mode\' must be str, not ' + type(mode).__name__)
    modes = set(mode)
    if modes - set('axrwb+t') or len(mode) > len(modes):
        raise ValueError('invalid mode: %r' % (mode,))
    creating, reading, writing, appending = 'x' in modes, 'r' in modes, 'w' in modes, 'a' in modes
    updating, binary = '+' in modes, 'b' in modes
    if 't' in modes and binary:
        raise ValueError("can't have text and binary mode at once")
    if creating + reading + writing + appending != 1:
        raise ValueError('Must have exactly one of create/read/write/append mode and at most one plus')
    if binary and encoding is not None:
        raise ValueError("binary mode doesn't take an encoding argument")
    if binary and errors is not None:
        raise ValueError("binary mode doesn't take an errors argument")
    if binary and newline is not None:
        raise ValueError("binary mode doesn't take a newline argument")
    raw = FileIO(file, ('x' if creating else 'r' if reading else 'w' if writing else 'a') + ('+' if updating else ''), closefd, opener)
    result = raw
    try:
        if appending:
            raw.seek(0, 2)
        if buffering == 0:
            if binary:
                return raw
            raise ValueError("can't have unbuffered text I/O")
        size = _io.DEFAULT_BUFFER_SIZE if buffering < 2 else buffering
        if updating:
            result = _io.BufferedRandom(raw, size)
        elif reading:
            result = _io.BufferedReader(raw, size)
        else:
            result = _io.BufferedWriter(raw, size)
        if binary:
            return result
        result = _io.TextIOWrapper(result, encoding or 'utf-8', errors, newline, buffering == 1)
        result.mode = mode
        return result
    except BaseException:
        result.close()
        raise


def open_code(path):
    return open(path, 'rb')


_io.FileIO = FileIO
_io.open = open
_io.open_code = open_code
builtins.open = open
if 'io' in sys.modules:
    sys.modules['io'].FileIO = FileIO
    sys.modules['io'].open = open
    sys.modules['io'].open_code = open_code


class _Loader:
    def __init__(self, name, path, package):
        self.name = name
        self.path = path
        self.package = package

    def create_module(self, spec):
        return None

    def get_filename(self, name=None):
        return self.path

    def is_package(self, name=None):
        return self.package

    def get_source(self, name=None):
        with open(self.path, 'rb') as file:
            return file.read().decode('utf-8')

    def get_code(self, name=None):
        with open(self.path, 'rb') as file:
            source = file.read()
        return _frozen_importlib._call_with_frames_removed(compile, source, self.path, 'exec')

    def get_data(self, path):
        with open(path, 'rb') as file:
            return file.read()

    def get_resource_reader(self, name=None):
        from importlib.resources.readers import FileReader
        return FileReader(self) if self.package else None

    def exec_module(self, module):
        module.__file__ = self.path
        _frozen_importlib._call_with_frames_removed(exec, self.get_code(), module.__dict__)


class _Sourceless(_Loader):
    def get_source(self, name=None):
        return None

    def get_code(self, name=None):
        import marshal
        from importlib.util import MAGIC_NUMBER
        with open(self.path, 'rb') as file:
            data = file.read()
        if data[:4] != MAGIC_NUMBER:
            raise ImportError(f'bad magic number in {self.name!r}: {data[:4]!r}', name=self.name, path=self.path)
        return marshal.loads(data[16:])


_loaded = []
_synthetic = []
_unfinished = False


class _Namespace:
    @staticmethod
    def create_module(spec):
        return None

    @staticmethod
    def exec_module(module):
        pass


_stdlib = set(sys.stdlib_module_names)
_stdlib.update(('_ast_unparse', '_hmac', '_py_warnings', '_remote_debugging', '_types', '_zstd', 'annotationlib', 'compression'))


def _is_zip(path):
    try:
        fd = posix.open(path, posix.O_RDONLY)
        try:
            head = posix.read(fd, 4)
        finally:
            posix.close(fd)
    except OSError:
        return False
    return head in (b'PK\x03\x04', b'PK\x05\x06')


def _archive(base):
    while base:
        try:
            kind = posix.stat(base).st_mode & 0o170000
        except OSError:
            parent = base.rpartition('/')[0]
            if parent == base:
                return None
            base = parent
            continue
        return base if kind == 0o100000 and _is_zip(base) else None
    return None


_dir_cache = {}
_dir_cache_gen = -1


def _dir_entries(base):
    global _dir_cache_gen
    gen = posix._fs_gen
    if _dir_cache_gen != gen:
        _dir_cache.clear()
        _dir_cache_gen = gen
    cached = _dir_cache.get(base, 0)
    if cached != 0:
        return cached
    try:
        kind = posix.stat(base).st_mode & 0o170000
    except OSError:
        result = 'archive' if _archive(base) is not None else None
    else:
        if kind == 0o040000:
            try:
                result = frozenset(posix.listdir(base))
            except OSError:
                result = None
        elif kind == 0o100000:
            result = 'archive' if _is_zip(base) else None
        else:
            result = None
    if len(_dir_cache) < 512:
        _dir_cache[base] = result
    return result


class _Finder:
    @staticmethod
    def find_spec(name, path=None, target=None):
        if path is None and name in _stdlib:
            return None
        tail = name.rpartition('.')[2]
        py_name = tail + '.py'
        pyc_name = tail + '.pyc'
        portions = []
        for base in sys.path if path is None else path:
            if not isinstance(base, str):
                continue
            if not base.startswith('/'):
                base = posix.getcwd() if base in ('', '.') else posix.getcwd() + '/' + base
            entries = _dir_entries(base)
            if entries is None:
                continue
            if entries == 'archive':
                import zipimport
                try:
                    importer = zipimport.zipimporter(base)
                except ImportError:
                    continue
                spec = importer.find_spec(name)
                if spec is not None:
                    _loaded.append(name)
                    return spec
                continue
            has_pkg = tail in entries
            has_py = py_name in entries
            has_pyc = pyc_name in entries
            if not (has_pkg or has_py or has_pyc):
                continue
            prefix = base.rstrip('/') + '/' + tail
            candidates = []
            if has_pkg:
                try:
                    if posix.stat(prefix).st_mode & 0o170000 == 0o040000:
                        portions.append(prefix)
                        sub = _dir_entries(prefix)
                        if isinstance(sub, frozenset):
                            if '__init__.py' in sub:
                                candidates.append((prefix + '/__init__.py', True))
                            if '__init__.pyc' in sub:
                                candidates.append((prefix + '/__init__.pyc', True))
                        else:
                            candidates.append((prefix + '/__init__.py', True))
                            candidates.append((prefix + '/__init__.pyc', True))
                except OSError:
                    pass
            if has_py:
                candidates.append((prefix + '.py', False))
            if has_pyc:
                candidates.append((prefix + '.pyc', False))
            for file, package in candidates:
                try:
                    if posix.stat(file).st_mode & 0o170000 != 0o100000:
                        continue
                except OSError:
                    continue
                loader = (_Sourceless if file.endswith('.pyc') else _Loader)(name, file, package)
                spec = _frozen_importlib.ModuleSpec(name, loader, origin=file, is_package=package)
                spec.has_location = True
                if file.endswith('.pyc'):
                    spec.cached = file
                if package:
                    spec.submodule_search_locations = [prefix]
                _loaded.append(name)
                return spec
        if not portions:
            return None
        spec = _frozen_importlib.ModuleSpec(name, _Namespace, is_package=True)
        spec.submodule_search_locations = portions
        _loaded.append(name)
        return spec

    @staticmethod
    def invalidate_caches():
        _dir_cache.clear()

    @staticmethod
    def find_distributions(context=None):
        from importlib.metadata import DistributionFinder, MetadataPathFinder
        return MetadataPathFinder.find_distributions(DistributionFinder.Context() if context is None else context)


sys.meta_path.append(_Finder)


class _Entry:
    def __init__(self, path):
        try:
            directory = posix.stat(path or '.').st_mode & 0o170000 == 0o040000
        except OSError:
            directory = False
        if not directory:
            raise ImportError('not a directory', path=path)
        self.path = path

    def find_spec(self, name, target=None):
        return _Finder.find_spec(name, [self.path])

    def iter_modules(self, prefix=''):
        base = self.path or '.'
        try:
            names = sorted(posix.listdir(base))
        except OSError:
            return
        seen = set()
        for name in names:
            stem, dot, suffix = name.partition('.')
            if dot and suffix == 'py' and stem.isidentifier() and stem != '__init__':
                package = False
            elif not dot and name.isidentifier():
                try:
                    posix.stat(base + '/' + name + '/__init__.py')
                except OSError:
                    continue
                package = True
            else:
                continue
            if stem not in seen:
                seen.add(stem)
                yield prefix + stem, package


sys.path_hooks.append(_Entry)


def _zipped(path):
    if _archive(path) is None:
        raise ImportError('not a zip archive', path=path)
    import zipimport
    return zipimport.zipimporter(path)


sys.path_hooks.append(_zipped)


def _patch_sysconfig(module):
    schemes = getattr(module, '_INSTALL_SCHEMES', None)
    if not isinstance(schemes, dict):
        return
    for name in ('posix_prefix', 'posix_venv'):
        scheme = schemes.get(name)
        if isinstance(scheme, dict):
            scheme['purelib'] = '{base}/lib/python{py_version_short}/site-packages'
            scheme['platlib'] = '{platbase}/{platlibdir}/python{py_version_short}/site-packages'


def _load_unlocked(spec, load=_frozen_importlib._load_unlocked):
    if isinstance(spec.loader, _Loader):
        return load(spec)
    was = _host.region(False)
    _host.importing(True)
    try:
        module = load(spec)
        if spec.name == 'sysconfig':
            _patch_sysconfig(module)
        return module
    finally:
        _host.importing(False)
        _host.region(was)


_frozen_importlib._load_unlocked = _load_unlocked


class _Shim:
    @staticmethod
    def find_spec(name, path=None, target=None):
        if name != 'subprocess':
            return None
        return _frozen_importlib.ModuleSpec(name, _Shim, origin='built-in')

    @staticmethod
    def create_module(spec):
        return None

    @staticmethod
    def exec_module(module):
        exec(_subprocess, module.__dict__)

    @staticmethod
    def invalidate_caches():
        pass


sys.meta_path.insert(0, _Shim)


class _FrozenFiles(_frozen_importlib.FrozenImporter):
    @staticmethod
    def get_resource_reader(name=None):
        spec = sys.modules[name].__spec__
        if spec.submodule_search_locations is None:
            return None
        from importlib.resources.readers import FileReader

        class _Path:
            path = spec.loader_state.filename

        return FileReader(_Path)


class _Located:
    @staticmethod
    def find_spec(name, path=None, target=None):
        if name.partition('.')[0] not in ('matplotlib', 'mpl_toolkits', 'numpy', 'tzdata'):
            return None
        spec = _frozen_importlib.FrozenImporter.find_spec(name)
        if spec is not None:
            tail = '/__init__.py' if spec.submodule_search_locations is not None else '.py'
            spec.loader_state.filename = '%s/lib/python%d.%d/site-packages/%s%s' % (sys.prefix, *sys.version_info[:2], name.replace('.', '/'), tail)
            spec.loader = _FrozenFiles
        return spec

    @staticmethod
    def invalidate_caches():
        pass


sys.meta_path.insert(0, _Located)


class _Resume:
    def __init__(self, module, loader):
        self.module = module
        self.loader = loader

    def create_module(self, spec):
        return self.module

    def exec_module(self, module):
        try:
            self.loader.exec_module(module)
        finally:
            module.__spec__.loader = self.loader

    def __getattr__(self, name):
        return getattr(self.loader, name)


class _Resumer:
    @staticmethod
    def find_spec(name, path=None, target=None):
        entry = _resumed.pop(name, None)
        if entry is None:
            return None
        module, spec = entry
        if not isinstance(spec.loader, _Resume):
            spec.loader = _Resume(module, spec.loader)
        else:
            spec.loader.module = module
        return spec

    @staticmethod
    def invalidate_caches():
        pass


_resumed = {}
sys.meta_path.insert(0, _Resumer)


def _stdio(fd, name, unbuffered=False):
    raw = FileIO(fd, 'r' if fd == 0 else 'w', False)
    raw.name = name
    if fd == 1:
        try:
            tty = raw.isatty()
        except Exception:
            tty = False
        text = _io.TextIOWrapper(_io.BufferedWriter(raw), 'utf-8', 'surrogateescape', '\n', tty or unbuffered, unbuffered)
    elif fd == 0:
        text = _io.TextIOWrapper(_io.BufferedReader(raw), 'utf-8', 'surrogateescape', '\n', False)
    else:
        text = _io.TextIOWrapper(_io.BufferedWriter(raw), 'utf-8', 'backslashreplace' if fd == 2 else 'surrogateescape', '\n', fd == 2)
    text.mode = 'r' if fd == 0 else 'w'
    return text


def _signals():
    module = type(sys)('_signal')
    handlers = {}

    def signal(number, handler):
        previous = handlers.get(number, module.SIG_DFL)
        handlers[number] = handler
        return previous

    def getsignal(number):
        return handlers.get(number, module.SIG_DFL)

    def default_int_handler(number, frame):
        raise KeyboardInterrupt

    def raise_signal(number):
        handler = getsignal(number)
        if callable(handler):
            handler(number, None)
        elif number == module.SIGINT and handler == module.SIG_DFL:
            raise KeyboardInterrupt

    module.SIG_DFL, module.SIG_IGN = 0, 1
    module.SIGHUP = 1
    module.SIGINT, module.SIGQUIT, module.SIGILL = 2, 3, 4
    module.SIGABRT, module.SIGFPE = 6, 8
    module.SIGSEGV, module.SIGPIPE, module.SIGALRM, module.SIGTERM = 11, 13, 14, 15
    module.SIGUSR1, module.SIGUSR2 = 10, 12
    module.SIGCHLD, module.SIGCONT, module.SIGSTOP, module.SIGTSTP = 17, 18, 19, 20
    module.NSIG = 65
    module._handlers = handlers
    module.signal = signal
    module.getsignal = getsignal
    module.alarm = lambda seconds=0: 0
    module.default_int_handler = default_int_handler
    module.raise_signal = raise_signal
    module.set_wakeup_fd = lambda fd, **options: -1
    module.valid_signals = lambda: set((1, 2, 3, 4, 6, 8, 10, 11, 12, 13, 14, 15, 17, 18, 19, 20))
    module.strsignal = lambda number: None
    return module


sys.modules.setdefault('_signal', _signals())


_gmtime, _localtime, _strftime, _ctime = time.gmtime, time.localtime, time.strftime, time.ctime


def _gmtime_now(seconds=None):
    return _gmtime(_host.now() if seconds is None else seconds)


def _localtime_now(seconds=None):
    return _localtime(_host.now() if seconds is None else seconds)


def _strftime_now(format, moment=None):
    return _strftime(format, _localtime_now() if moment is None else moment)


def _ctime_now(seconds=None):
    return _ctime(_host.now() if seconds is None else seconds)


time.time = _host.now
time.time_ns = lambda: int(_host.now() * 1000000000)
time.monotonic = time.perf_counter = time.process_time = _host.monotonic
time.monotonic_ns = time.perf_counter_ns = time.process_time_ns = lambda: int(_host.monotonic() * 1000000000)
time.sleep = lambda seconds: _host.sleep(float(seconds))
time.gmtime = _gmtime_now
time.localtime = _localtime_now
time.strftime = _strftime_now
time.ctime = _ctime_now
if not hasattr(time, 'timezone'):
    time.timezone = time.altzone = time.daylight = 0
    time.tzname = ('UTC', 'UTC')


def _site_dir():
    return sys.prefix + '/lib/python%d.%d/site-packages' % sys.version_info[:2]


def _is_core(name, module):
    if name in ('__main__', 'sitecustomize', 'usercustomize'):
        return False
    spec = getattr(module, '__spec__', None)
    if spec is None:
        return name in sys.builtin_module_names or name in ('posix', '_signal', '_host')
    loader = spec.loader
    if isinstance(loader, (_Loader, _Namespace)):
        return False
    origin = spec.origin
    if origin in ('built-in', 'frozen'):
        return True
    if loader in (_frozen_importlib.BuiltinImporter, _frozen_importlib.FrozenImporter, _FrozenFiles, _Shim):
        return True
    return False


def _run_pth(directory):
    entries = _dir_entries(directory)
    if not isinstance(entries, frozenset):
        return
    names = sorted(name for name in entries if name.endswith('.pth'))
    for name in names:
        path = directory.rstrip('/') + '/' + name
        try:
            with open(path, 'rb') as file:
                raw = file.read()
        except OSError:
            continue
        text = raw.decode('utf-8', 'surrogateescape')
        for line in text.splitlines():
            stripped = line.strip()
            if not stripped or stripped.startswith('#'):
                continue
            if stripped.startswith(('import ', 'import\t')):
                try:
                    exec(stripped, {})
                except BaseException as error:
                    if _host.halted():
                        raise
                    import traceback
                    traceback.print_exception(error)
                continue
            target = stripped if stripped.startswith('/') else directory.rstrip('/') + '/' + stripped
            try:
                resolved = posix._abs(target).decode('utf-8', 'surrogateescape')
                if posix.stat(resolved).st_mode & 0o170000 == 0o040000 and resolved not in sys.path:
                    sys.path.append(resolved)
            except OSError:
                continue


def _run_sitecustomize():
    spec = _Finder.find_spec('sitecustomize')
    if spec is None:
        return
    sys.modules.pop('sitecustomize', None)
    before = set(sys.modules)
    try:
        _frozen_importlib._load_unlocked(spec)
    except BaseException as error:
        if _host.halted():
            raise
        import traceback
        traceback.print_exception(error)
    for name in list(sys.modules):
        if name not in before and not _is_core(name, sys.modules[name]):
            _synthetic.append(name)


def _init_site(site_dir):
    _run_pth(site_dir)
    _run_sitecustomize()


posix._boot_site = _init_site
posix._site_dir = _site_dir
posix._loaded = _loaded
posix._is_core = _is_core
posix._stdio = _stdio

_warnings_base = None
_builtins_base = None
_meta_path_base = None
_path_hooks_base = None
_int_digits_base = 4300
_gc_collect_fn = None
_gc_enable_fn = None
_gc_threshold_fn = None
_gc_runs = 0
_np_hooked = False
_np_dirty = False
_pd_hooked = False
_pd_dirty = False


def _start(argv, first, flags=0):
    unbuffered = bool(flags & 1)
    isolated = bool(flags & 2)
    no_site = bool(flags & 4)
    no_env = bool(flags & 8)
    safe_path = bool(flags & 16)
    global _unfinished, _warnings_base
    posix._reset()
    if 'matplotlib' in sys.modules:
        try:
            __import__('nanocode_matplotlib')._reset()
        except Exception:
            pass
    try:
        import warnings
        if _warnings_base is None:
            _warnings_base = warnings.filters[:], warnings.defaultaction
        else:
            warnings.filters[:] = _warnings_base[0]
            warnings.defaultaction = _warnings_base[1]
            warnings.onceregistry.clear()
            warnings._filters_mutated()
    except Exception:
        pass
    for name in ('random', 'numpy.random'):
        random = sys.modules.get(name)
        if random is not None:
            try:
                random.seed()
            except Exception:
                pass
    if _unfinished:
        for name, module in list(sys.modules.items()):
            spec = getattr(module, '__spec__', None)
            if getattr(spec, '_initializing', False):
                del sys.modules[name]
                if name not in _loaded:
                    _resumed[name] = module, spec
    _unfinished = True
    while _loaded:
        sys.modules.pop(_loaded.pop(), None)
    while _synthetic:
        sys.modules.pop(_synthetic.pop(), None)
    if 'os' in sys.modules:
        fresh = dict(posix.environ)
        environ = sys.modules['os'].environ
        environ._data.clear()
        environ._data.update(fresh)
    global _builtins_base, _meta_path_base, _path_hooks_base, _int_digits_base, _gc_collect_fn, _gc_enable_fn, _gc_threshold_fn
    if _builtins_base is None:
        _builtins_base = dict(builtins.__dict__)
        _meta_path_base = list(sys.meta_path)
        _path_hooks_base = list(sys.path_hooks)
        _int_digits_base = sys.get_int_max_str_digits()
        import gc as _gc_mod
        _gc_collect_fn = _gc_mod.collect
        _gc_enable_fn = _gc_mod.enable
        _gc_threshold_fn = _gc_mod.set_threshold
    else:
        builtins.__dict__.clear()
        builtins.__dict__.update(_builtins_base)
        sys.meta_path[:] = _meta_path_base
        sys.path_hooks[:] = _path_hooks_base
        sys.path_importer_cache.clear()
        sys.set_int_max_str_digits(_int_digits_base)
        _gc_enable_fn()
        _gc_threshold_fn(700, 10, 10)
    warnings = sys.modules.get('warnings')
    if warnings is not None and hasattr(warnings, '_showwarning_orig'):
        warnings.showwarning = warnings._showwarning_orig
    elif warnings is not None:
        warnings._showwarning_orig = warnings.showwarning
    global _np_hooked, _np_dirty, _pd_hooked, _pd_dirty
    sig = sys.modules.get('_signal')
    if sig is not None:
        handlers = getattr(sig, '_handlers', None)
        if isinstance(handlers, dict):
            handlers.clear()
    np = sys.modules.get('numpy')
    if np is not None:
        try:
            if not _np_hooked:
                _np_hooked = True
                _orig_seterr = np.seterr
                _orig_print = np.set_printoptions
                def _tracked_seterr(*args, **kwargs):
                    global _np_dirty
                    _np_dirty = True
                    return _orig_seterr(*args, **kwargs)
                def _tracked_print(*args, **kwargs):
                    global _np_dirty
                    _np_dirty = True
                    return _orig_print(*args, **kwargs)
                np.seterr = _tracked_seterr
                np.set_printoptions = _tracked_print
                _orig_seterr(divide='warn', over='warn', under='ignore', invalid='warn')
                _orig_print()
                _np_dirty = False
            elif _np_dirty:
                np.seterr(divide='warn', over='warn', under='ignore', invalid='warn')
                np.set_printoptions()
                _np_dirty = False
        except Exception:
            pass
    pd = sys.modules.get('pandas')
    if pd is not None:
        try:
            if not _pd_hooked:
                cfg = getattr(getattr(pd, '_config', None), 'config', None)
                orig_set = getattr(cfg, '_set_option', None)
                if callable(orig_set):
                    _pd_hooked = True
                    def _tracked_pd_set(*args, **kwargs):
                        global _pd_dirty
                        _pd_dirty = True
                        return orig_set(*args, **kwargs)
                    cfg._set_option = _tracked_pd_set
                pd.reset_option('all')
                _pd_dirty = False
            elif _pd_dirty:
                pd.reset_option('all')
                _pd_dirty = False
        except Exception:
            pass
    sys.excepthook = sys.__excepthook__
    events = sys.modules.get('asyncio.events')
    if events is not None:
        events._set_running_loop(None)
    logging = sys.modules.get('logging')
    if logging is not None:
        logging.disable(logging.NOTSET)
        logger_dict = logging.Logger.manager.loggerDict
        for name in list(logger_dict):
            if name.split('.', 1)[0] not in sys.modules:
                logger_dict.pop(name, None)
        for logger in [logging.root, *logger_dict.values()]:
            if isinstance(logger, logging.Logger):
                for handler in logger.handlers[:]:
                    logger.removeHandler(handler)
                logger.setLevel(logging.WARNING if logger is logging.root else logging.NOTSET)
                logger.disabled = False
                logger.propagate = True
    decimal = sys.modules.get('_pydecimal')
    if decimal is not None:
        decimal.setcontext(decimal.Context())
    sys.argv = argv
    sys.executable = sys._base_executable = '/usr/bin/python3'
    ignore_env = no_env or isolated
    omit_first = safe_path or isolated
    extra = []
    if not ignore_env and posix.environ.get(b'PYTHONPATH'):
        for entry in posix.environ.get(b'PYTHONPATH', b'').split(b':'):
            entry = posix._abs(entry or b'.').decode('utf-8', 'surrogateescape')
            if entry not in extra:
                extra.append(entry)
    site_dir = _site_dir()
    path = []
    if not omit_first:
        path.append(posix._abs(first).decode('utf-8', 'surrogateescape') if first else '')
    path.extend(extra)
    if not no_site:
        path.append(site_dir)
    sys.path[:] = path
    sys.stdin = sys.__stdin__ = _stdio(0, '<stdin>')
    unbuffered = unbuffered or (not ignore_env and bool(posix.environ.get(b'PYTHONUNBUFFERED')))
    sys.stdout = sys.__stdout__ = _stdio(1, '<stdout>', unbuffered)
    sys.stderr = sys.__stderr__ = _stdio(2, '<stderr>')
    if not no_site:
        _init_site(site_dir)


def _standard(top):
    import _imp
    return top in _stdlib or _imp.is_builtin(top) or _imp.is_frozen(top)


def _missing(names):
    missing = []
    for name in names:
        top = name.partition('.')[0]
        if name in sys.modules or _frozen_importlib.FrozenImporter.find_spec(top) is not None:
            continue
        probed = len(_loaded)
        spec = _Finder.find_spec(top)
        del _loaded[probed:]
        if spec is not None and '/site-packages/' not in (spec.origin or ''):
            continue
        try:
            __import__(name)
        except ModuleNotFoundError as error:
            missing += (name, 'standard' if _standard(top) else 'package', str(error))
        except ImportError:
            pass
    return missing


def _absent(module):
    top = module.partition('.')[0]
    try:
        found = _frozen_importlib._find_spec(top, None) is not None
    except ImportError:
        found = False
    if found:
        return []
    return [module, 'standard' if _standard(top) else 'package', 'No module named %r' % (top,)]


def _flush():
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except Exception:
            pass


def _finish(stopped):
    import atexit
    _flush()
    if stopped:
        atexit._clear()
    else:
        try:
            atexit._run_exitfuncs()
        except Exception:
            pass
    main = sys.modules.get('__main__')
    if main is not None:
        main.__dict__.clear()
    _flush()
    for name in ('last_exc', 'last_type', 'last_value', 'last_traceback'):
        sys.__dict__.pop(name, None)
    linecache = sys.modules.get('linecache')
    if linecache is not None:
        linecache.clearcache()
    global _gc_runs, _unfinished
    _dir_cache.clear()
    _gc_runs += 1
    gen = 2 if stopped or (_gc_runs & 15) == 0 else 0
    if _gc_collect_fn is not None:
        _gc_collect_fn(gen)
    else:
        import gc
        gc.collect(gen)
    _unfinished = stopped
