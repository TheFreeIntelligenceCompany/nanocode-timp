//! internal shared module for compression libraries

use crate::vm::{
    PyResult, VirtualMachine,
    function::{ArgBytesLike, OptionalArg, PySsize},
};

pub(crate) const DECOMPRESS_INIT_CHUNK: usize = 16 * 1024;
pub(crate) const DECOMPRESS_MAX_CHUNK: usize = 256 * 1024;

pub(crate) fn reserve_decompress_chunk(
    vm: &VirtualMachine,
    out: &[u8],
    capacity: usize,
    step: usize,
) -> PyResult<()> {
    let grow = out.len().saturating_add(step).saturating_sub(capacity);
    vm.reserve(step.max(grow))?;
    vm.step()
}

pub(crate) fn charge_decompress_bytes(vm: &VirtualMachine, produced: usize) -> PyResult<()> {
    vm.spend_many(((produced / 64) as u64).max(1))
}

#[derive(FromArgs)]
pub(crate) struct DecompressArgs {
    #[pyarg(positional)]
    data: ArgBytesLike,
    // Omitted max_length is 0, which means unlimited for this call.
    #[pyarg(any, optional, py_default = "0")]
    max_length: OptionalArg<PySsize>,
}

impl DecompressArgs {
    pub(crate) fn data(&self) -> crate::common::borrow::BorrowedValue<'_, [u8]> {
        self.data.borrow_buf()
    }
    pub(crate) fn raw_max_length(&self) -> Option<isize> {
        self.max_length.into_option()
    }
}

#[derive(FromArgs)]
pub(crate) struct DecompressorArgs {
    #[pyarg(any)]
    data: ArgBytesLike,
    // Missing max_length is unlimited, shown as -1.
    #[pyarg(any, optional, py_default = "-1")]
    max_length: OptionalArg<PySsize>,
}

impl DecompressorArgs {
    pub(crate) fn data(&self) -> crate::common::borrow::BorrowedValue<'_, [u8]> {
        self.data.borrow_buf()
    }

    pub(crate) fn max_length(&self) -> Option<usize> {
        self.max_length
            .into_option()
            .and_then(|value| usize::try_from(value).ok())
    }
}
