// spell-checker:ignore compressobj decompressobj zdict chunksize zlibmodule

pub(crate) use zlib::module_def;

#[pymodule]
mod zlib {
    use crate::compression::{
        DECOMPRESS_INIT_CHUNK, DECOMPRESS_MAX_CHUNK, DecompressArgs, DecompressorArgs,
        charge_decompress_bytes, reserve_decompress_chunk,
    };
    use crate::vm::{
        Py, PyObject, PyObjectRef, PyPayload, PyResult, VirtualMachine,
        builtins::{PyBaseExceptionRef, PyBytes, PyBytesRef, PyType, PyTypeRef},
        common::lock::PyMutex,
        convert::TryFromBorrowedObject,
        function::{ArgBytesLike, ArgIndex, OptionalArg, PySize, PySsize},
        object::PyAtomicRef,
        types::Constructor,
    };
    use alloc::fmt;
    use core::sync::atomic::{AtomicBool, Ordering};
    use rustpython_common::compression::zlib as backend;

    #[pyattr]
    use rustpython_common::compression::zlib::{
        Z_BEST_COMPRESSION, Z_BEST_SPEED, Z_BLOCK, Z_DEFAULT_COMPRESSION, Z_DEFAULT_STRATEGY,
        Z_DEFLATED as DEFLATED, Z_FILTERED, Z_FINISH, Z_FIXED, Z_FULL_FLUSH, Z_HUFFMAN_ONLY,
        Z_NO_COMPRESSION, Z_NO_FLUSH, Z_PARTIAL_FLUSH, Z_RLE, Z_SYNC_FLUSH, Z_TREES,
    };

    #[pyattr(name = "__version__")]
    const __VERSION__: &str = "1.0";

    // We statically link libz-rs, so the compile-time and runtime versions
    // always match.
    #[pyattr(name = "ZLIB_RUNTIME_VERSION")]
    #[pyattr]
    const ZLIB_VERSION: &str = backend::version();

    #[pyattr]
    const MAX_WBITS: i32 = backend::MAX_WBITS;
    #[pyattr]
    const DEF_BUF_SIZE: usize = backend::DEF_BUF_SIZE;
    #[pyattr]
    const DEF_MEM_LEVEL: u8 = backend::DEF_MEM_LEVEL;

    #[pyattr(once)]
    fn error(vm: &VirtualMachine) -> PyTypeRef {
        vm.ctx.new_exception_type(
            "zlib",
            "error",
            Some(vec![vm.ctx.exceptions.exception_type.to_owned()]),
        )
    }

    #[derive(FromArgs)]
    struct Adler32Args {
        #[pyarg(positional)]
        data: ArgBytesLike,
        #[pyarg(positional, default = 1)]
        value: ArgIndex,
    }

    #[pyfunction]
    fn adler32(args: Adler32Args) -> u32 {
        let Adler32Args { data, value } = args;
        data.with_ref(|data| {
            let value = value.into_int_ref().as_u32_mask();
            backend::adler32(value, data)
        })
    }

    #[derive(FromArgs)]
    struct Crc32Args {
        #[pyarg(positional)]
        data: ArgBytesLike,
        #[pyarg(positional, default = 0)]
        value: ArgIndex,
    }

    #[pyfunction]
    fn crc32(args: Crc32Args) -> u32 {
        let Crc32Args { data, value } = args;
        crate::binascii::crc32(data, value)
    }

    #[derive(FromArgs)]
    struct PyFuncCompressArgs {
        #[pyarg(positional)]
        data: ArgBytesLike,
        #[pyarg(any, default = ::Z_DEFAULT_COMPRESSION)]
        level: Level,
        #[pyarg(any, default = ::MAX_WBITS)]
        wbits: i32,
    }

    #[pyfunction]
    fn compress(args: PyFuncCompressArgs, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
        let PyFuncCompressArgs { data, level, wbits } = args;
        let level = level
            .value()
            .ok_or_else(|| new_zlib_error("Bad compression level", vm))?;
        let encoded = data.with_ref(|data| backend::compress(data, level, wbits));
        encoded
            .map(|data| vm.ctx.new_bytes(data))
            .map_err(|err| new_init_or_zlib_error(err, vm))
    }

    #[derive(FromArgs)]
    struct PyFuncDecompressArgs {
        #[pyarg(positional)]
        data: ArgBytesLike,
        #[pyarg(any, default = ::MAX_WBITS)]
        wbits: i32,
        #[pyarg(any, default = ::DEF_BUF_SIZE)]
        bufsize: PySize,
    }

    #[pyfunction]
    fn decompress(args: PyFuncDecompressArgs, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
        let PyFuncDecompressArgs {
            data,
            wbits,
            bufsize,
        } = args;
        let mut decoder = backend::Decompressor::new(wbits, None)
            .map_err(|err| new_init_or_zlib_error(err, vm))?;
        if bufsize == 0 {
            return Err(new_zlib_error(
                "Error -5 while decompressing data: incomplete or truncated stream",
                vm,
            ));
        }
        data.with_ref(|data| {
            let mut out = Vec::new();
            let mut chunk_size = bufsize.clamp(1, DECOMPRESS_MAX_CHUNK);
            let mut first = true;
            loop {
                reserve_decompress_chunk(vm, &out, out.capacity(), chunk_size)?;
                let chunk = if first {
                    first = false;
                    decoder.decompress(data, Some(chunk_size))
                } else {
                    let tail = decoder.unconsumed_tail().to_vec();
                    decoder.decompress(&tail, Some(chunk_size))
                }
                .map_err(|err| new_zlib_error(err, vm))?;
                let produced = chunk.len();
                if out.is_empty() {
                    out = chunk;
                } else {
                    out.extend_from_slice(&chunk);
                }
                charge_decompress_bytes(vm, produced)?;
                if decoder.eof() || decoder.unconsumed_tail().is_empty() {
                    break;
                }
                chunk_size = chunk_size.saturating_mul(2).min(DECOMPRESS_MAX_CHUNK);
            }
            if !decoder.eof() {
                return Err(new_zlib_error(
                    "Error -5 while decompressing data: incomplete or truncated stream",
                    vm,
                ));
            }
            Ok(out)
        })
    }

    #[derive(FromArgs)]
    struct DecompressobjArgs {
        #[pyarg(any, default = ::MAX_WBITS)]
        wbits: i32,
        // Missing dictionary is empty bytes.
        #[pyarg(any, optional, py_default = "b''")]
        zdict: OptionalArg<ArgBytesLike>,
    }

    fn owned_dict(zdict: OptionalArg<ArgBytesLike>) -> Option<Vec<u8>> {
        zdict
            .into_option()
            .map(|dict| dict.with_ref(|data| data.to_vec()))
    }

    #[pyfunction]
    fn decompressobj(args: DecompressobjArgs, vm: &VirtualMachine) -> PyResult<PyDecompress> {
        let decompress = backend::Decompressor::new(args.wbits, owned_dict(args.zdict))
            .map_err(|err| new_init_or_zlib_error(err, vm))?;
        Ok(PyDecompress {
            inner: PyMutex::new(PyDecompressInner {
                decompress,
                unused_data: vm.ctx.empty_bytes.clone(),
                unconsumed_tail: vm.ctx.empty_bytes.clone(),
            }),
        })
    }

    struct PyDecompressInner {
        decompress: backend::Decompressor,
        unused_data: PyBytesRef,
        unconsumed_tail: PyBytesRef,
    }

    impl PyDecompressInner {
        fn sync_visible_state(&mut self, vm: &VirtualMachine) {
            if self.unused_data.as_bytes() != self.decompress.unused_data() {
                self.unused_data = vm.ctx.new_bytes(self.decompress.unused_data().to_vec());
            }
            if self.unconsumed_tail.as_bytes() != self.decompress.unconsumed_tail() {
                self.unconsumed_tail = vm.ctx.new_bytes(self.decompress.unconsumed_tail().to_vec());
            }
        }
    }

    #[pyattr]
    #[pyclass(name = "Decompress", traverse)]
    #[derive(PyPayload)]
    struct PyDecompress {
        #[pytraverse(skip)]
        inner: PyMutex<PyDecompressInner>,
    }

    impl fmt::Debug for PyDecompress {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "zlib.Decompress")
        }
    }

    #[pyclass(flags(DISALLOW_INSTANTIATION))]
    impl PyDecompress {
        fn copy_inner(&self, vm: &VirtualMachine) -> PyResult<Self> {
            let inner = self.inner.lock();
            let decompress = inner
                .decompress
                .copy()
                .map_err(|err| vm.new_value_error(err))?;
            Ok(Self {
                inner: PyMutex::new(PyDecompressInner {
                    decompress,
                    unused_data: inner.unused_data.clone(),
                    unconsumed_tail: inner.unconsumed_tail.clone(),
                }),
            })
        }

        #[pygetset]
        fn eof(zelf: &Py<Self>) -> bool {
            zelf.inner.lock().decompress.eof()
        }

        #[pygetset]
        fn unused_data(zelf: &Py<Self>) -> PyBytesRef {
            zelf.inner.lock().unused_data.clone()
        }

        #[pygetset]
        fn unconsumed_tail(zelf: &Py<Self>) -> PyBytesRef {
            zelf.inner.lock().unconsumed_tail.clone()
        }

        #[pymethod]
        fn decompress(
            zelf: &Py<Self>,
            args: DecompressArgs,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<u8>> {
            let max_length: usize = args
                .raw_max_length()
                .unwrap_or(0)
                .try_into()
                .map_err(|_| vm.new_value_error("max_length must be non-negative"))?;
            let mut remaining = (max_length != 0).then_some(max_length);
            let data = &*args.data();

            let mut inner = zelf.inner.lock();
            let mut out = Vec::new();
            let mut chunk_size = DECOMPRESS_INIT_CHUNK;
            let mut first = true;
            let outcome: PyResult<()> = loop {
                let step = remaining.map_or(chunk_size, |left| left.min(chunk_size));
                if let Err(err) = reserve_decompress_chunk(vm, &out, out.capacity(), step) {
                    break Err(err);
                }
                let chunk = if first {
                    first = false;
                    inner.decompress.decompress(data, Some(step))
                } else {
                    let tail = inner.decompress.unconsumed_tail().to_vec();
                    inner.decompress.decompress(&tail, Some(step))
                };
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(err) => break Err(new_zlib_error(err, vm)),
                };
                let produced = chunk.len();
                if let Some(left) = remaining.as_mut() {
                    *left = left.saturating_sub(produced);
                }
                if out.is_empty() {
                    out = chunk;
                } else {
                    out.extend_from_slice(&chunk);
                }
                if let Err(err) = charge_decompress_bytes(vm, produced) {
                    break Err(err);
                }
                if inner.decompress.eof()
                    || inner.decompress.unconsumed_tail().is_empty()
                    || remaining == Some(0)
                {
                    break Ok(());
                }
                chunk_size = chunk_size.saturating_mul(2).min(DECOMPRESS_MAX_CHUNK);
            };
            inner.sync_visible_state(vm);
            outcome?;
            Ok(out)
        }

        #[pymethod]
        fn flush(
            zelf: &Py<Self>,
            length: OptionalArg<PySsize>,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<u8>> {
            let length = match length {
                OptionalArg::Present(value) if value <= 0 => {
                    return Err(vm.new_value_error("length must be greater than zero"));
                }
                OptionalArg::Present(value) => value as usize,
                OptionalArg::Missing => DEF_BUF_SIZE,
            };

            let mut inner = zelf.inner.lock();
            let mut out = Vec::new();
            let mut chunk_size = length.clamp(1, DECOMPRESS_MAX_CHUNK);
            let outcome: PyResult<()> = loop {
                if inner.decompress.is_finished()
                    || inner.decompress.eof()
                    || inner.decompress.unconsumed_tail().is_empty()
                {
                    break Ok(());
                }
                if let Err(err) = reserve_decompress_chunk(vm, &out, out.capacity(), chunk_size) {
                    break Err(err);
                }
                let tail = inner.decompress.unconsumed_tail().to_vec();
                let chunk = match inner.decompress.decompress(&tail, Some(chunk_size)) {
                    Ok(chunk) => chunk,
                    Err(err) => break Err(new_zlib_error(err, vm)),
                };
                let produced = chunk.len();
                if out.is_empty() {
                    out = chunk;
                } else {
                    out.extend_from_slice(&chunk);
                }
                if let Err(err) = charge_decompress_bytes(vm, produced) {
                    break Err(err);
                }
                chunk_size = chunk_size.saturating_mul(2).min(DECOMPRESS_MAX_CHUNK);
            };
            if let Err(err) = outcome {
                inner.sync_visible_state(vm);
                return Err(err);
            }
            let result = inner.decompress.flush(length.min(DECOMPRESS_MAX_CHUNK));
            inner.sync_visible_state(vm);
            let flushed = result.map_err(|err| new_zlib_error(err, vm))?;
            if out.is_empty() {
                Ok(flushed)
            } else {
                out.extend_from_slice(&flushed);
                Ok(out)
            }
        }

        #[pymethod]
        fn copy(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Self> {
            zelf.copy_inner(vm)
        }

        #[pymethod(name = "__copy__")]
        fn copy_dunder(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Self> {
            zelf.copy_inner(vm)
        }

        #[pymethod(name = "__deepcopy__")]
        fn deepcopy(zelf: &Py<Self>, _memo: PyObjectRef, vm: &VirtualMachine) -> PyResult<Self> {
            zelf.copy_inner(vm)
        }
    }

    #[derive(FromArgs)]
    struct CompressobjArgs {
        #[pyarg(any, default = ::Z_DEFAULT_COMPRESSION)]
        level: Level,
        #[pyarg(any, default = ::DEFLATED)]
        method: i32,
        #[pyarg(any, default = ::MAX_WBITS)]
        wbits: i32,
        #[pyarg(any, name = "memLevel", default = ::DEF_MEM_LEVEL)]
        mem_level: u8,
        #[pyarg(any, default = ::Z_DEFAULT_STRATEGY)]
        strategy: i32,
        // Missing dictionary is None.
        #[pyarg(any, optional, py_default = "None")]
        zdict: OptionalArg<ArgBytesLike>,
    }

    #[pyfunction]
    fn compressobj(args: CompressobjArgs, vm: &VirtualMachine) -> PyResult<PyCompress> {
        let CompressobjArgs {
            level,
            method,
            wbits,
            mem_level,
            strategy,
            zdict,
        } = args;
        let level = level
            .value()
            .ok_or_else(|| vm.new_value_error("Invalid initialization option"))?;
        let zdict = owned_dict(zdict);
        let compress = backend::Compressor::new(
            level,
            method,
            wbits,
            mem_level.into(),
            strategy,
            zdict.as_deref(),
        )
        .map_err(|err| new_init_or_zlib_error(err, vm))?;
        Ok(PyCompress {
            inner: PyMutex::new(compress),
        })
    }

    #[pyattr]
    #[pyclass(name = "Compress", traverse)]
    #[derive(PyPayload)]
    struct PyCompress {
        #[pytraverse(skip)]
        inner: PyMutex<backend::Compressor>,
    }

    impl fmt::Debug for PyCompress {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "zlib.Compress")
        }
    }

    #[pyclass(flags(DISALLOW_INSTANTIATION))]
    impl PyCompress {
        fn copy_inner(&self, vm: &VirtualMachine) -> PyResult<Self> {
            let compress = self
                .inner
                .lock()
                .copy()
                .map_err(|err| vm.new_value_error(err))?;
            Ok(Self {
                inner: PyMutex::new(compress),
            })
        }

        #[pymethod]
        fn compress(zelf: &Py<Self>, data: ArgBytesLike, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
            data.with_ref(|data| zelf.inner.lock().compress(data))
                .map_err(|err| new_zlib_error(err, vm))
        }

        #[pymethod]
        fn flush(
            zelf: &Py<Self>,
            mode: OptionalArg<i32>,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<u8>> {
            zelf.inner
                .lock()
                .flush(mode.unwrap_or(Z_FINISH))
                .map_err(|err| new_zlib_error(err, vm))
        }

        #[pymethod]
        fn copy(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Self> {
            zelf.copy_inner(vm)
        }

        #[pymethod(name = "__copy__")]
        fn copy_dunder(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Self> {
            zelf.copy_inner(vm)
        }

        #[pymethod(name = "__deepcopy__")]
        fn deepcopy(zelf: &Py<Self>, _memo: PyObjectRef, vm: &VirtualMachine) -> PyResult<Self> {
            zelf.copy_inner(vm)
        }
    }

    fn new_zlib_error(message: impl Into<String>, vm: &VirtualMachine) -> PyBaseExceptionRef {
        vm.new_exception_msg(vm.class("zlib", "error"), message.into().into())
    }

    fn new_init_or_zlib_error(
        error: backend::InitError,
        vm: &VirtualMachine,
    ) -> PyBaseExceptionRef {
        match error {
            backend::InitError::InvalidOption => {
                vm.new_value_error("Invalid initialization option")
            }
            backend::InitError::Zlib(message) => new_zlib_error(message, vm),
        }
    }

    struct Level(Option<i32>);

    impl Level {
        const fn new(level: i32) -> Self {
            if matches!(
                level,
                Z_DEFAULT_COMPRESSION | Z_NO_COMPRESSION..=Z_BEST_COMPRESSION
            ) {
                Self(Some(level))
            } else {
                Self(None)
            }
        }

        const fn value(self) -> Option<i32> {
            self.0
        }
    }

    impl From<i32> for Level {
        fn from(level: i32) -> Self {
            Self::new(level)
        }
    }

    impl<'a> TryFromBorrowedObject<'a> for Level {
        fn try_from_borrowed_object(vm: &VirtualMachine, obj: &'a PyObject) -> PyResult<Self> {
            let level: i32 = obj.try_index(vm)?.try_to_primitive(vm)?;
            Ok(Self::new(level))
        }
    }

    struct PyZlibDecompressorInner {
        decompress: backend::ZlibDecompressor,
    }

    #[pyattr]
    #[pyclass(name = "_ZlibDecompressor", traverse)]
    #[derive(PyPayload)]
    struct ZlibDecompressor {
        #[pytraverse(skip)]
        inner: PyMutex<PyZlibDecompressorInner>,
        #[pymember]
        #[pytraverse(skip)]
        eof: AtomicBool,
        #[pymember]
        #[pytraverse(skip)]
        needs_input: AtomicBool,
        #[pymember(type = "object_ex")]
        unused_data: PyAtomicRef<Option<PyObject>>,
    }

    impl fmt::Debug for ZlibDecompressor {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "zlib._ZlibDecompressor")
        }
    }

    // `decompressobj` shows MAX_WBITS. This constructor shows the integer.
    #[derive(FromArgs)]
    struct ZlibDecompressorArgs {
        #[pyarg(any, default = MAX_WBITS)]
        wbits: i32,
        // Missing dictionary is empty bytes.
        #[pyarg(any, optional, py_default = "b''")]
        zdict: OptionalArg<ArgBytesLike>,
    }

    impl Constructor for ZlibDecompressor {
        type Args = ZlibDecompressorArgs;

        fn py_new(_cls: &Py<PyType>, args: Self::Args, vm: &VirtualMachine) -> PyResult<Self> {
            let decompress = backend::ZlibDecompressor::new(args.wbits, owned_dict(args.zdict))
                .map_err(|err| new_init_or_zlib_error(err, vm))?;
            Ok(Self {
                inner: PyMutex::new(PyZlibDecompressorInner { decompress }),
                eof: AtomicBool::new(false),
                needs_input: AtomicBool::new(true),
                unused_data: PyAtomicRef::from(Some(vm.ctx.empty_bytes.clone().into())),
            })
        }
    }

    #[pyclass(with(Constructor))]
    impl ZlibDecompressor {
        #[pymethod]
        fn decompress(
            zelf: &Py<Self>,
            args: DecompressorArgs,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<u8>> {
            let mut remaining = args.max_length();
            let data = &*args.data();

            let mut inner = zelf.inner.lock();
            let mut out = Vec::new();
            let mut chunk_size = DECOMPRESS_INIT_CHUNK;
            let mut first = true;
            let outcome: PyResult<()> = loop {
                let step = remaining.map_or(chunk_size, |left| left.min(chunk_size));
                if step > 0 {
                    if let Err(err) = reserve_decompress_chunk(vm, &out, out.capacity(), step) {
                        break Err(err);
                    }
                } else if let Err(err) = vm.step() {
                    break Err(err);
                }
                let input = if first {
                    first = false;
                    data
                } else {
                    &[]
                };
                let chunk = match inner.decompress.decompress(input, Some(step)) {
                    Ok(chunk) => chunk,
                    Err(err) => {
                        break Err(match err {
                            backend::DecompressError::Zlib(err) => new_zlib_error(err, vm),
                            backend::DecompressError::Eof => {
                                vm.new_eof_error("End of stream already reached")
                            }
                        });
                    }
                };
                let produced = chunk.len();
                if let Some(left) = remaining.as_mut() {
                    *left = left.saturating_sub(produced);
                }
                if out.is_empty() {
                    out = chunk;
                } else {
                    out.extend_from_slice(&chunk);
                }
                if let Err(err) = charge_decompress_bytes(vm, produced) {
                    break Err(err);
                }
                if inner.decompress.eof() || inner.decompress.needs_input() || remaining == Some(0)
                {
                    break Ok(());
                }
                chunk_size = chunk_size.saturating_mul(2).min(DECOMPRESS_MAX_CHUNK);
            };
            zelf.eof.store(inner.decompress.eof(), Ordering::Relaxed);
            zelf.needs_input
                .store(inner.decompress.needs_input(), Ordering::Relaxed);
            let stale = zelf.unused_data.deref().is_none_or(|obj| {
                obj.downcast_ref::<PyBytes>()
                    .is_none_or(|bytes| bytes.as_bytes() != inner.decompress.unused_data())
            });
            if stale {
                let bytes = vm.ctx.new_bytes(inner.decompress.unused_data().to_vec());
                let _previous = unsafe { zelf.unused_data.swap(Some(bytes.into())) };
            }
            outcome?;
            Ok(out)
        }
    }
}
