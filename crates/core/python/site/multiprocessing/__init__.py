import array as _array
import logging as _logging
import os as _os
import queue as _queue
import threading as _threading


class ProcessError(Exception):
    pass


class BufferTooShort(ProcessError):
    pass


class TimeoutError(ProcessError):
    pass


class AuthenticationError(ProcessError):
    pass


class Process:
    def __init__(self, group=None, target=None, name=None, args=(), kwargs=None, *, daemon=None):
        self._target = target
        self._args = tuple(args)
        self._kwargs = dict(kwargs) if kwargs is not None else {}
        self._name = name or type(self).__name__
        self._daemon = bool(daemon) if daemon is not None else False
        self._exitcode = None
        self._pid = None
        self._authkey = b''

    @property
    def name(self):
        return self._name

    @name.setter
    def name(self, value):
        self._name = value

    @property
    def daemon(self):
        return self._daemon

    @daemon.setter
    def daemon(self, value):
        self._daemon = bool(value)

    @property
    def pid(self):
        return self._pid

    @property
    def ident(self):
        return self._pid

    @property
    def exitcode(self):
        return self._exitcode

    @property
    def authkey(self):
        return self._authkey

    @authkey.setter
    def authkey(self, value):
        self._authkey = bytes(value)

    def run(self):
        if self._target is not None:
            self._target(*self._args, **self._kwargs)

    def start(self):
        self._pid = _os.getpid()
        try:
            self.run()
            self._exitcode = 0
        except SystemExit as exc:
            code = exc.code
            self._exitcode = 0 if code is None else (code if isinstance(code, int) else 1)
        except Exception:
            self._exitcode = 1
            raise

    def join(self, timeout=None):
        return None

    def is_alive(self):
        return False

    def terminate(self):
        return None

    def kill(self):
        return None

    def close(self):
        return None


_main_process = Process(name='MainProcess', daemon=False)
_main_process._pid = 1


class Queue(_queue.Queue):
    def close(self):
        return None

    def join_thread(self):
        return None

    def cancel_join_thread(self):
        return None


class SimpleQueue(_queue.SimpleQueue):
    def close(self):
        return None


class JoinableQueue(Queue):
    pass


class AsyncResult:
    def __init__(self, value=None, error=None):
        self._value = value
        self._error = error

    def get(self, timeout=None):
        if self._error is not None:
            raise self._error
        return self._value

    def wait(self, timeout=None):
        return None

    def ready(self):
        return True

    def successful(self):
        return self._error is None


ApplyResult = AsyncResult
MapResult = AsyncResult


class Pool:
    def __init__(self, processes=None, initializer=None, initargs=(), maxtasksperchild=None, context=None):
        self._processes = processes or 1
        self._closed = False
        if initializer is not None:
            initializer(*initargs)

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        self.terminate()
        return False

    def apply(self, func, args=(), kwds=None):
        return func(*args, **(kwds or {}))

    def apply_async(self, func, args=(), kwds=None, callback=None, error_callback=None):
        try:
            res = func(*args, **(kwds or {}))
        except Exception as exc:
            if error_callback is not None:
                error_callback(exc)
            return AsyncResult(error=exc)
        if callback is not None:
            callback(res)
        return AsyncResult(value=res)

    def map(self, func, iterable, chunksize=None):
        return [func(item) for item in iterable]

    def map_async(self, func, iterable, chunksize=None, callback=None, error_callback=None):
        try:
            res = [func(item) for item in iterable]
        except Exception as exc:
            if error_callback is not None:
                error_callback(exc)
            return AsyncResult(error=exc)
        if callback is not None:
            callback(res)
        return AsyncResult(value=res)

    def imap(self, func, iterable, chunksize=1):
        for item in iterable:
            yield func(item)

    def imap_unordered(self, func, iterable, chunksize=1):
        for item in iterable:
            yield func(item)

    def starmap(self, func, iterable, chunksize=None):
        return [func(*item) for item in iterable]

    def starmap_async(self, func, iterable, chunksize=None, callback=None, error_callback=None):
        try:
            res = [func(*item) for item in iterable]
        except Exception as exc:
            if error_callback is not None:
                error_callback(exc)
            return AsyncResult(error=exc)
        if callback is not None:
            callback(res)
        return AsyncResult(value=res)

    def close(self):
        self._closed = True

    def terminate(self):
        self._closed = True

    def join(self):
        return None


ThreadPool = Pool


def _default_value(typecode):
    if isinstance(typecode, str):
        return b'\x00' if typecode == 'c' else (0.0 if typecode in ('f', 'd') else 0)
    try:
        return typecode().value
    except Exception:
        return 0


class _SynchronizedValue:
    def __init__(self, typecode_or_type, *args, lock=True):
        self._typecode = typecode_or_type
        self.value = args[0] if args else _default_value(typecode_or_type)
        self._lock = _threading.RLock() if lock is True else (None if lock is False else lock)

    def get_lock(self):
        return self._lock

    def get_obj(self):
        return self

    def __enter__(self):
        if self._lock is not None:
            self._lock.acquire()
        return self

    def __exit__(self, *args):
        if self._lock is not None:
            self._lock.release()
        return False


class _SynchronizedArray:
    def __init__(self, typecode_or_type, size_or_initializer, *, lock=True):
        self._typecode = typecode_or_type
        if isinstance(typecode_or_type, str) and typecode_or_type in 'bBhHiIlLqQfd':
            if isinstance(size_or_initializer, int):
                self._data = _array.array(typecode_or_type, [0] * size_or_initializer)
            else:
                self._data = _array.array(typecode_or_type, size_or_initializer)
        elif isinstance(size_or_initializer, int):
            fill = _default_value(typecode_or_type)
            self._data = [fill] * size_or_initializer
        else:
            self._data = list(size_or_initializer)
        self._lock = _threading.RLock() if lock is True else (None if lock is False else lock)

    def __len__(self):
        return len(self._data)

    def __getitem__(self, key):
        return self._data[key]

    def __setitem__(self, key, value):
        self._data[key] = value

    def __iter__(self):
        return iter(self._data)

    def get_lock(self):
        return self._lock

    def get_obj(self):
        return self._data

    def __enter__(self):
        if self._lock is not None:
            self._lock.acquire()
        return self

    def __exit__(self, *args):
        if self._lock is not None:
            self._lock.release()
        return False


def Value(typecode_or_type, *args, lock=True):
    return _SynchronizedValue(typecode_or_type, *args, lock=lock)


def RawValue(typecode_or_type, *args):
    return _SynchronizedValue(typecode_or_type, *args, lock=False)


def Array(typecode_or_type, size_or_initializer, *, lock=True):
    return _SynchronizedArray(typecode_or_type, size_or_initializer, lock=lock)


def RawArray(typecode_or_type, size_or_initializer):
    return _SynchronizedArray(typecode_or_type, size_or_initializer, lock=False)


class Connection:
    def __init__(self, inbox, outbox):
        self._inbox = inbox
        self._outbox = outbox
        self.closed = False

    def send(self, obj):
        if self.closed or self._outbox is None:
            raise OSError('connection is closed')
        self._outbox.put(obj)

    def recv(self):
        if self.closed or self._inbox is None:
            raise OSError('connection is closed')
        if self._inbox.empty():
            raise EOFError
        return self._inbox.get()

    def send_bytes(self, buf, offset=0, size=None):
        data = bytes(memoryview(buf)[offset:None if size is None else offset + size])
        self.send(data)

    def recv_bytes(self, maxlength=None):
        data = self.recv()
        if not isinstance(data, (bytes, bytearray)):
            data = bytes(data)
        if maxlength is not None and len(data) > maxlength:
            raise OSError('message too long')
        return bytes(data)

    def poll(self, timeout=0.0):
        return self._inbox is not None and not self._inbox.empty()

    def close(self):
        self.closed = True

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.close()
        return False


def Pipe(duplex=True):
    q1 = _queue.Queue()
    q2 = _queue.Queue() if duplex else None
    return Connection(q1, q2), Connection(q2, q1)


class Namespace:
    def __init__(self, **kwds):
        self.__dict__.update(kwds)

    def __repr__(self):
        items = ', '.join(f'{k}={v!r}' for k, v in sorted(self.__dict__.items()))
        return f'Namespace({items})'


class _Manager:
    def dict(self, *args, **kwargs):
        return dict(*args, **kwargs)

    def list(self, *args, **kwargs):
        return list(*args, **kwargs)

    def Queue(self, maxsize=0):
        return Queue(maxsize)

    def JoinableQueue(self, maxsize=0):
        return JoinableQueue(maxsize)

    def Value(self, typecode, value):
        return Value(typecode, value)

    def Array(self, typecode, sequence):
        return Array(typecode, sequence)

    def Lock(self):
        return Lock()

    def RLock(self):
        return RLock()

    def Event(self):
        return Event()

    def Semaphore(self, value=1):
        return Semaphore(value)

    def BoundedSemaphore(self, value=1):
        return BoundedSemaphore(value)

    def Condition(self, lock=None):
        return Condition(lock)

    def Barrier(self, parties, action=None, timeout=None):
        return Barrier(parties, action=action, timeout=timeout)

    def Namespace(self):
        return Namespace()

    def start(self):
        return None

    def shutdown(self):
        return None

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.shutdown()
        return False


def Manager():
    return _Manager()


Lock = _threading.Lock
RLock = _threading.RLock
Event = _threading.Event
Semaphore = _threading.Semaphore
BoundedSemaphore = _threading.BoundedSemaphore
Condition = _threading.Condition
Barrier = _threading.Barrier


def cpu_count():
    return 1


def current_process():
    return _main_process


def parent_process():
    return None


def active_children():
    return []


def freeze_support():
    return None


def allow_connection_pickling():
    return None


_start_method = 'spawn'


def get_all_start_methods():
    return ['spawn']


def get_start_method(allow_none=False):
    return _start_method


def set_start_method(method, force=False):
    global _start_method
    _start_method = method


def set_executable(executable):
    return None


def get_logger():
    return _logging.getLogger('multiprocessing')


def log_to_stderr(level=None):
    logger = get_logger()
    if level is not None:
        logger.setLevel(level)
    return logger


class _Context:
    ProcessError = ProcessError
    BufferTooShort = BufferTooShort
    TimeoutError = TimeoutError
    AuthenticationError = AuthenticationError
    Process = Process
    Pool = Pool
    Queue = Queue
    SimpleQueue = SimpleQueue
    JoinableQueue = JoinableQueue
    Lock = staticmethod(Lock)
    RLock = staticmethod(RLock)
    Event = staticmethod(Event)
    Semaphore = staticmethod(Semaphore)
    BoundedSemaphore = staticmethod(BoundedSemaphore)
    Condition = staticmethod(Condition)
    Barrier = staticmethod(Barrier)
    Value = staticmethod(Value)
    RawValue = staticmethod(RawValue)
    Array = staticmethod(Array)
    RawArray = staticmethod(RawArray)
    Pipe = staticmethod(Pipe)
    Manager = staticmethod(Manager)
    cpu_count = staticmethod(cpu_count)
    current_process = staticmethod(current_process)
    parent_process = staticmethod(parent_process)
    active_children = staticmethod(active_children)
    freeze_support = staticmethod(freeze_support)
    get_logger = staticmethod(get_logger)
    log_to_stderr = staticmethod(log_to_stderr)
    get_start_method = staticmethod(get_start_method)
    set_start_method = staticmethod(set_start_method)
    get_all_start_methods = staticmethod(get_all_start_methods)

    def get_context(self, method=None):
        return self


_default_context = _Context()


def get_context(method=None):
    return _default_context
