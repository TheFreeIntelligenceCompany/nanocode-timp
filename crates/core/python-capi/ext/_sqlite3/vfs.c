/* SQLite's operating-system layer for nanocode: database files are the Python program's own
 * files, opened through io.open and os, so they live where its other files do (the workspace),
 * never in the host's file system. SQLite is built with SQLITE_OS_OTHER, so this file supplies
 * sqlite3_os_init. One thread runs every program that uses it, so locking is tracked in memory. */
#include <Python.h>
#include <stdlib.h>
#include <string.h>

#include "sqlite3.h"

typedef struct nanocode_shm nanocode_shm;
struct nanocode_shm {
    char *path;
    int refs;
    int page_count;
    int page_size;
    unsigned char **pages;
    unsigned int excl_mask;
    int shared_counts[SQLITE_SHM_NLOCK];
    nanocode_shm *next;
};

static nanocode_shm *nanocode_shm_list = NULL;

typedef struct {
    sqlite3_file base;
    PyObject *file;
    char *path;
    int delete_on_close;
    int readonly;
    nanocode_shm *shm;
    unsigned int excl_mask;
    unsigned int shared_mask;
} nanocode_file;

static char *
nanocode_strdup(const char *text)
{
    if (text == NULL) {
        return NULL;
    }
    size_t len = strlen(text) + 1;
    char *copy = (char *)sqlite3_malloc64((sqlite3_uint64)len);
    if (copy != NULL) {
        memcpy(copy, text, len);
    }
    return copy;
}

static PyObject *
nanocode_module(const char *name)
{
    return PyImport_ImportModule(name);
}

static PyObject *
nanocode_call(const char *module, const char *function, const char *format, ...)
{
    PyObject *loaded = nanocode_module(module);
    if (loaded == NULL) {
        return NULL;
    }
    PyObject *callable = PyObject_GetAttrString(loaded, function);
    Py_DECREF(loaded);
    if (callable == NULL) {
        return NULL;
    }
    va_list arguments;
    va_start(arguments, format);
    PyObject *tuple = Py_VaBuildValue(format, arguments);
    va_end(arguments);
    if (tuple == NULL) {
        Py_DECREF(callable);
        return NULL;
    }
    if (!PyTuple_Check(tuple)) {
        PyObject *single = PyTuple_Pack(1, tuple);
        Py_DECREF(tuple);
        tuple = single;
        if (tuple == NULL) {
            Py_DECREF(callable);
            return NULL;
        }
    }
    PyObject *result = PyObject_CallObject(callable, tuple);
    Py_DECREF(tuple);
    Py_DECREF(callable);
    return result;
}

static int
nanocode_failed(int code)
{
    PyErr_Clear();
    return code;
}

static void
nanocode_shm_free(nanocode_shm *shm)
{
    if (shm == NULL) {
        return;
    }
    for (int i = 0; i < shm->page_count; i++) {
        sqlite3_free(shm->pages[i]);
    }
    sqlite3_free(shm->pages);
    sqlite3_free(shm->path);
    sqlite3_free(shm);
}

static int
nanocode_shm_unmap(sqlite3_file *base, int delete_flag)
{
    (void)delete_flag;
    nanocode_file *file = (nanocode_file *)base;
    nanocode_shm *shm = file->shm;
    if (shm == NULL) {
        return SQLITE_OK;
    }
    shm->excl_mask &= ~file->excl_mask;
    file->excl_mask = 0;
    for (int i = 0; i < SQLITE_SHM_NLOCK; i++) {
        if (file->shared_mask & (1U << i)) {
            if (shm->shared_counts[i] > 0) {
                shm->shared_counts[i]--;
            }
        }
    }
    file->shared_mask = 0;
    file->shm = NULL;
    shm->refs--;
    if (shm->refs <= 0) {
        nanocode_shm **cursor = &nanocode_shm_list;
        while (*cursor != NULL) {
            if (*cursor == shm) {
                *cursor = shm->next;
                break;
            }
            cursor = &(*cursor)->next;
        }
        nanocode_shm_free(shm);
    }
    return SQLITE_OK;
}

static int
nanocode_shm_map(sqlite3_file *base, int page, int page_size, int extend, void volatile **out)
{
    nanocode_file *file = (nanocode_file *)base;
    *out = NULL;
    if (page < 0 || page_size <= 0) {
        return SQLITE_IOERR_SHMMAP;
    }
    nanocode_shm *shm = file->shm;
    if (shm == NULL) {
        const char *key = file->path != NULL ? file->path : "";
        for (nanocode_shm *cursor = nanocode_shm_list; cursor != NULL; cursor = cursor->next) {
            if (cursor->path != NULL && strcmp(cursor->path, key) == 0) {
                shm = cursor;
                break;
            }
        }
        if (shm == NULL) {
            shm = (nanocode_shm *)sqlite3_malloc64(sizeof(nanocode_shm));
            if (shm == NULL) {
                return SQLITE_NOMEM;
            }
            memset(shm, 0, sizeof(nanocode_shm));
            shm->path = nanocode_strdup(key);
            if (shm->path == NULL) {
                sqlite3_free(shm);
                return SQLITE_NOMEM;
            }
            shm->page_size = page_size;
            shm->next = nanocode_shm_list;
            nanocode_shm_list = shm;
        }
        shm->refs++;
        file->shm = shm;
    }
    if (page >= shm->page_count) {
        if (!extend) {
            *out = NULL;
            return SQLITE_OK;
        }
        int needed = page + 1;
        unsigned char **resized = (unsigned char **)sqlite3_realloc64(
            shm->pages, (sqlite3_uint64)needed * sizeof(unsigned char *));
        if (resized == NULL) {
            return SQLITE_NOMEM;
        }
        shm->pages = resized;
        for (int i = shm->page_count; i < needed; i++) {
            unsigned char *buf = (unsigned char *)sqlite3_malloc64((sqlite3_uint64)page_size);
            if (buf == NULL) {
                return SQLITE_NOMEM;
            }
            memset(buf, 0, (size_t)page_size);
            shm->pages[i] = buf;
            shm->page_count = i + 1;
        }
        shm->page_size = page_size;
    }
    *out = shm->pages[page];
    return SQLITE_OK;
}

static int
nanocode_shm_lock(sqlite3_file *base, int offset, int count, int flags)
{
    nanocode_file *file = (nanocode_file *)base;
    nanocode_shm *shm = file->shm;
    if (shm == NULL) {
        return SQLITE_OK;
    }
    if (offset < 0 || count <= 0 || offset + count > SQLITE_SHM_NLOCK) {
        return SQLITE_IOERR_SHMLOCK;
    }
    unsigned int mask = (count == 1) ? (1U << offset) : (((1U << count) - 1U) << offset);
    if (flags & SQLITE_SHM_UNLOCK) {
        if (flags & SQLITE_SHM_EXCLUSIVE) {
            shm->excl_mask &= ~(file->excl_mask & mask);
            file->excl_mask &= ~mask;
        }
        else {
            for (int i = offset; i < offset + count; i++) {
                if (file->shared_mask & (1U << i)) {
                    if (shm->shared_counts[i] > 0) {
                        shm->shared_counts[i]--;
                    }
                    file->shared_mask &= ~(1U << i);
                }
            }
        }
        return SQLITE_OK;
    }
    if (flags & SQLITE_SHM_EXCLUSIVE) {
        if ((shm->excl_mask & ~file->excl_mask) & mask) {
            return SQLITE_BUSY;
        }
        for (int i = offset; i < offset + count; i++) {
            int own = (file->shared_mask & (1U << i)) ? 1 : 0;
            if (shm->shared_counts[i] > own) {
                return SQLITE_BUSY;
            }
        }
        shm->excl_mask |= mask;
        file->excl_mask |= mask;
        return SQLITE_OK;
    }
    if ((shm->excl_mask & ~file->excl_mask) & mask) {
        return SQLITE_BUSY;
    }
    for (int i = offset; i < offset + count; i++) {
        if (!(file->shared_mask & (1U << i))) {
            shm->shared_counts[i]++;
            file->shared_mask |= (1U << i);
        }
    }
    return SQLITE_OK;
}

static void
nanocode_shm_barrier(sqlite3_file *base)
{
    (void)base;
}

static int
nanocode_seek(nanocode_file *file, sqlite3_int64 offset)
{
    PyObject *done = PyObject_CallMethod(file->file, "seek", "L", (long long)offset);
    if (done == NULL) {
        return 0;
    }
    Py_DECREF(done);
    return 1;
}

static int
nanocode_close(sqlite3_file *base)
{
    nanocode_file *file = (nanocode_file *)base;
    if (file->shm != NULL) {
        nanocode_shm_unmap(base, 1);
    }
    int rc = SQLITE_OK;
    if (file->file != NULL) {
        PyObject *done = PyObject_CallMethod(file->file, "close", NULL);
        Py_CLEAR(file->file);
        if (done == NULL) {
            rc = nanocode_failed(SQLITE_IOERR_CLOSE);
        }
        else {
            Py_DECREF(done);
        }
    }
    if (file->delete_on_close && file->path != NULL && file->path[0] != '\0') {
        PyObject *removed = nanocode_call("os", "remove", "(s)", file->path);
        if (removed == NULL) {
            PyErr_Clear();
        }
        else {
            Py_DECREF(removed);
        }
    }
    if (file->path != NULL) {
        sqlite3_free(file->path);
        file->path = NULL;
    }
    return rc;
}

static int
nanocode_read(sqlite3_file *base, void *buffer, int amount, sqlite3_int64 offset)
{
    nanocode_file *file = (nanocode_file *)base;
    if (!nanocode_seek(file, offset)) {
        return nanocode_failed(SQLITE_IOERR_READ);
    }
    PyObject *data = PyObject_CallMethod(file->file, "read", "i", amount);
    if (data == NULL) {
        return nanocode_failed(SQLITE_IOERR_READ);
    }
    char *bytes;
    Py_ssize_t length;
    if (PyBytes_AsStringAndSize(data, &bytes, &length) < 0) {
        Py_DECREF(data);
        return nanocode_failed(SQLITE_IOERR_READ);
    }
    if (length > amount) {
        length = amount;
    }
    memcpy(buffer, bytes, (size_t)length);
    Py_DECREF(data);
    if (length < amount) {
        memset((char *)buffer + length, 0, (size_t)(amount - length));
        return SQLITE_IOERR_SHORT_READ;
    }
    return SQLITE_OK;
}

static int
nanocode_write(sqlite3_file *base, const void *buffer, int amount, sqlite3_int64 offset)
{
    nanocode_file *file = (nanocode_file *)base;
    if (!nanocode_seek(file, offset)) {
        return nanocode_failed(SQLITE_IOERR_WRITE);
    }
    PyObject *done = PyObject_CallMethod(file->file, "write", "y#", (const char *)buffer,
                                         (Py_ssize_t)amount);
    if (done == NULL) {
        return nanocode_failed(SQLITE_IOERR_WRITE);
    }
    Py_DECREF(done);
    return SQLITE_OK;
}

static int
nanocode_truncate(sqlite3_file *base, sqlite3_int64 size)
{
    nanocode_file *file = (nanocode_file *)base;
    PyObject *done = PyObject_CallMethod(file->file, "truncate", "L", (long long)size);
    if (done == NULL) {
        return nanocode_failed(SQLITE_IOERR_TRUNCATE);
    }
    Py_DECREF(done);
    return SQLITE_OK;
}

static int
nanocode_sync(sqlite3_file *base, int flags)
{
    (void)flags;
    nanocode_file *file = (nanocode_file *)base;
    PyObject *done = PyObject_CallMethod(file->file, "flush", NULL);
    if (done == NULL) {
        return nanocode_failed(SQLITE_IOERR_FSYNC);
    }
    Py_DECREF(done);
    return SQLITE_OK;
}

static int
nanocode_file_size(sqlite3_file *base, sqlite3_int64 *size)
{
    nanocode_file *file = (nanocode_file *)base;
    PyObject *end = PyObject_CallMethod(file->file, "seek", "ii", 0, 2);
    if (end == NULL) {
        return nanocode_failed(SQLITE_IOERR_FSTAT);
    }
    *size = PyLong_AsLongLong(end);
    Py_DECREF(end);
    if (*size < 0 && PyErr_Occurred()) {
        return nanocode_failed(SQLITE_IOERR_FSTAT);
    }
    return SQLITE_OK;
}

static int
nanocode_lock(sqlite3_file *base, int level)
{
    (void)base;
    (void)level;
    return SQLITE_OK;
}

static int
nanocode_reserved(sqlite3_file *base, int *reserved)
{
    (void)base;
    *reserved = 0;
    return SQLITE_OK;
}

static int
nanocode_control(sqlite3_file *base, int operation, void *argument)
{
    (void)base;
    if (operation == SQLITE_FCNTL_HAS_MOVED && argument != NULL) {
        *(int *)argument = 0;
        return SQLITE_OK;
    }
    return SQLITE_NOTFOUND;
}

static int
nanocode_sector_size(sqlite3_file *base)
{
    (void)base;
    return 4096;
}

static int
nanocode_characteristics(sqlite3_file *base)
{
    (void)base;
    return 0;
}

static const sqlite3_io_methods nanocode_methods = {
    2,
    nanocode_close,
    nanocode_read,
    nanocode_write,
    nanocode_truncate,
    nanocode_sync,
    nanocode_file_size,
    nanocode_lock,
    nanocode_lock,
    nanocode_reserved,
    nanocode_control,
    nanocode_sector_size,
    nanocode_characteristics,
    nanocode_shm_map,
    nanocode_shm_lock,
    nanocode_shm_barrier,
    nanocode_shm_unmap,
};

static int
nanocode_exists(const char *path)
{
    PyObject *exists = nanocode_call("os.path", "exists", "(s)", path);
    if (exists == NULL) {
        PyErr_Clear();
        return 0;
    }
    int found = PyObject_IsTrue(exists);
    Py_DECREF(exists);
    return found > 0;
}

static int
nanocode_open(sqlite3_vfs *vfs, sqlite3_filename name, sqlite3_file *base, int flags,
              int *out_flags)
{
    (void)vfs;
    nanocode_file *file = (nanocode_file *)base;
    memset(file, 0, sizeof(nanocode_file));
    int actual_flags = flags;
    file->delete_on_close = (flags & SQLITE_OPEN_DELETEONCLOSE) != 0;
    file->readonly = (flags & SQLITE_OPEN_READONLY) != 0;
    if (name == NULL || name[0] == '\0') {
        file->file = nanocode_call("io", "BytesIO", "()");
    }
    else {
        int exists = nanocode_exists(name);
        if (exists && (flags & SQLITE_OPEN_EXCLUSIVE)) {
            return SQLITE_CANTOPEN;
        }
        if (!exists && !(flags & SQLITE_OPEN_CREATE)) {
            return SQLITE_CANTOPEN;
        }
        const char *mode = file->readonly ? "rb" : exists ? "r+b" : "w+b";
        file->file = nanocode_call("io", "open", "(ssi)", name, mode, 0);
        if (file->file == NULL && !file->readonly && exists &&
            PyErr_ExceptionMatches(PyExc_PermissionError)) {
            PyErr_Clear();
            file->file = nanocode_call("io", "open", "(ssi)", name, "rb", 0);
            if (file->file != NULL) {
                file->readonly = 1;
                actual_flags = (flags & ~SQLITE_OPEN_READWRITE) | SQLITE_OPEN_READONLY;
            }
        }
        if (file->file != NULL) {
            file->path = nanocode_strdup(name);
        }
    }
    if (file->file == NULL) {
        return nanocode_failed(SQLITE_CANTOPEN);
    }
    if (out_flags != NULL) {
        *out_flags = actual_flags;
    }
    file->base.pMethods = &nanocode_methods;
    return SQLITE_OK;
}

static int
nanocode_delete(sqlite3_vfs *vfs, const char *name, int sync)
{
    (void)vfs;
    (void)sync;
    PyObject *done = nanocode_call("os", "remove", "(s)", name);
    if (done == NULL) {
        if (PyErr_ExceptionMatches(PyExc_FileNotFoundError)) {
            return nanocode_failed(SQLITE_IOERR_DELETE_NOENT);
        }
        return nanocode_failed(SQLITE_IOERR_DELETE);
    }
    Py_DECREF(done);
    return SQLITE_OK;
}

static int
nanocode_access(sqlite3_vfs *vfs, const char *name, int flags, int *result)
{
    (void)vfs;
    if (flags == SQLITE_ACCESS_EXISTS) {
        *result = nanocode_exists(name);
        return SQLITE_OK;
    }
    PyObject *os = nanocode_module("os");
    if (os == NULL) {
        return nanocode_failed(SQLITE_IOERR_ACCESS);
    }
    PyObject *mode = PyObject_GetAttrString(os, flags == SQLITE_ACCESS_READWRITE ? "W_OK" : "R_OK");
    Py_DECREF(os);
    if (mode == NULL) {
        return nanocode_failed(SQLITE_IOERR_ACCESS);
    }
    PyObject *allowed = nanocode_call("os", "access", "(sO)", name, mode);
    Py_DECREF(mode);
    if (allowed == NULL) {
        return nanocode_failed(SQLITE_IOERR_ACCESS);
    }
    *result = PyObject_IsTrue(allowed) > 0;
    Py_DECREF(allowed);
    return SQLITE_OK;
}

static int
nanocode_full_pathname(sqlite3_vfs *vfs, const char *name, int size, char *out)
{
    (void)vfs;
    PyObject *path = nanocode_call("os.path", "abspath", "(s)", name);
    if (path == NULL) {
        return nanocode_failed(SQLITE_CANTOPEN);
    }
    Py_ssize_t length;
    const char *text = PyUnicode_AsUTF8AndSize(path, &length);
    if (text == NULL || length + 1 > size) {
        Py_DECREF(path);
        return nanocode_failed(SQLITE_CANTOPEN);
    }
    memcpy(out, text, (size_t)length + 1);
    Py_DECREF(path);
    return SQLITE_OK;
}

static int
nanocode_randomness(sqlite3_vfs *vfs, int size, char *out)
{
    (void)vfs;
    memset(out, 0, (size_t)size);
    PyObject *data = nanocode_call("os", "urandom", "(i)", size);
    if (data == NULL) {
        PyErr_Clear();
        return size;
    }
    char *bytes;
    Py_ssize_t length;
    if (PyBytes_AsStringAndSize(data, &bytes, &length) == 0) {
        memcpy(out, bytes, (size_t)(length < size ? length : size));
    }
    else {
        PyErr_Clear();
    }
    Py_DECREF(data);
    return size;
}

static int
nanocode_sleep(sqlite3_vfs *vfs, int microseconds)
{
    (void)vfs;
    return microseconds;
}

static int
nanocode_current_time_int64(sqlite3_vfs *vfs, sqlite3_int64 *now)
{
    (void)vfs;
    PyObject *seconds = nanocode_call("time", "time", "()");
    if (seconds == NULL) {
        return nanocode_failed(SQLITE_ERROR);
    }
    double value = PyFloat_AsDouble(seconds);
    Py_DECREF(seconds);
    *now = (sqlite3_int64)(value * 1000.0) + (sqlite3_int64)210866760000000LL;
    return SQLITE_OK;
}

static int
nanocode_current_time(sqlite3_vfs *vfs, double *now)
{
    sqlite3_int64 milliseconds = 0;
    int code = nanocode_current_time_int64(vfs, &milliseconds);
    *now = (double)milliseconds / 86400000.0;
    return code;
}

static int
nanocode_last_error(sqlite3_vfs *vfs, int size, char *out)
{
    (void)vfs;
    (void)size;
    (void)out;
    return 0;
}

static sqlite3_vfs nanocode_vfs = {
    2,
    sizeof(nanocode_file),
    1024,
    NULL,
    "nanocode",
    NULL,
    nanocode_open,
    nanocode_delete,
    nanocode_access,
    nanocode_full_pathname,
    NULL,
    NULL,
    NULL,
    NULL,
    nanocode_randomness,
    nanocode_sleep,
    nanocode_current_time,
    nanocode_last_error,
    nanocode_current_time_int64,
    NULL,
    NULL,
    NULL,
};

int
sqlite3_os_init(void)
{
    return sqlite3_vfs_register(&nanocode_vfs, 1);
}

int
sqlite3_os_end(void)
{
    return SQLITE_OK;
}
