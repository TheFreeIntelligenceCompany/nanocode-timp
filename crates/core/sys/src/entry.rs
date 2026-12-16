use crate::libc;
use std::{
    ffi::CStr,
    process::ExitCode,
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
};

static COUNT: AtomicUsize = AtomicUsize::new(0);
static ARGUMENTS: AtomicPtr<*const libc::c_char> = AtomicPtr::new(std::ptr::null_mut());

pub const VERSION_ARGUMENTS: &[&CStr] = &[c"--version", c"-V"];

pub const SHORT_LIVED_ARGUMENTS: &[&CStr] = &[
    c"--version",
    c"-V",
    c"--help",
    c"-h",
    c"help",
    c"sessions",
    c"default",
    c"defaults",
    c"models",
    c"log",
];

pub fn only_argument_in(candidates: &[&CStr]) -> bool {
    let arguments = ARGUMENTS.load(Ordering::Acquire);
    COUNT.load(Ordering::Acquire) == 2
        && candidates.contains(&unsafe { CStr::from_ptr(*arguments.add(1)) })
}

pub fn print(mut bytes: &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() {
        let written =
            unsafe { libc::write(libc::STDOUT_FILENO, bytes.as_ptr().cast(), bytes.len()) };
        if written < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
            continue;
        }
        bytes = &bytes[usize::try_from(written).expect("a successful write returns a count")..];
    }
    Ok(())
}

pub fn prepare(count: libc::c_int, arguments: *const *const libc::c_char) {
    ARGUMENTS.store(arguments.cast_mut(), Ordering::Release);
    COUNT.store(
        usize::try_from(count).expect("argc is not negative"),
        Ordering::Release,
    );
    for fd in 0..=2 {
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EBADF)
            && unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) } == -1
        {
            unsafe { libc::abort() }
        }
    }
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    unsafe { libc::mallopt(libc::M_ARENA_MAX, 1) };
}

pub fn first_argument_is(candidate: &CStr) -> bool {
    let arguments = ARGUMENTS.load(Ordering::Acquire);
    COUNT.load(Ordering::Acquire) >= 2 && unsafe { CStr::from_ptr(*arguments.add(1)) } == candidate
}

pub fn first_argument_in(candidates: &[&CStr]) -> bool {
    let arguments = ARGUMENTS.load(Ordering::Acquire);
    COUNT.load(Ordering::Acquire) >= 2
        && candidates.contains(&unsafe { CStr::from_ptr(*arguments.add(1)) })
}

pub fn split_read_only_segments() {
    if only_argument_in(VERSION_ARGUMENTS) || first_argument_in(SHORT_LIVED_ARGUMENTS) {
        return;
    }
    unsafe {
        libc::dl_iterate_phdr(Some(split_object), std::ptr::null_mut());
    }
    release_file_pages();
}

pub fn split_read_only_segments_in_background() {
    if only_argument_in(VERSION_ARGUMENTS) || first_argument_in(SHORT_LIVED_ARGUMENTS) {
        return;
    }
    if std::thread::Builder::new()
        .name("nanocode-split".to_owned())
        .spawn(split_read_only_segments)
        .is_err()
    {
        split_read_only_segments();
    }
}

const SPLIT_PAGES: usize = 3;

/// Drops the file pages the dynamic linker left mapped in the read-only segments of every loaded object and splits
/// those segments into SPLIT_PAGES-page runs everywhere but nanocode's hot text (.text.hot, which build.rs lays out
/// from text.order) and the unwind tables. A read fault maps up to 64 KiB of the page cache around it, clamped to its
/// mapping: the hot text, which a session runs nearly all of, keeps whole windows and so takes fewer faults, while a
/// fault in the cold text, the read-only data or a shared library maps at most SPLIT_PAGES pages instead of the window
/// around one function or constant. The unwind tables stay whole: a run there costs a split and saves next to
/// nothing. The runs alternate MADV_DONTDUMP, which only splits the mapping (core dumps leave file-backed text out
/// anyway); unlike the MADV_RANDOM of split_read_only_segments it keeps readahead, so a binary not yet in the page
/// cache still reads in large chunks. Runs before main in every dist or lite binary that links this crate on x86_64
/// Linux (cfg nanocode_text_order), so hosts that embed nanocode get it as the CLI does.
#[cfg(nanocode_text_order)]
pub fn split_cold_segments() {
    unsafe extern "C" {
        static __nanocode_text_hot_start: u8;
        static __nanocode_text_hot_end: u8;
    }
    let mut hot = [
        (&raw const __nanocode_text_hot_start).addr(),
        (&raw const __nanocode_text_hot_end).addr(),
    ];
    unsafe { libc::dl_iterate_phdr(Some(split_cold_object), (&raw mut hot).cast()) };
}

#[cfg(nanocode_text_order)]
unsafe extern "C" fn split_cold_object(
    info: *mut libc::dl_phdr_info,
    _: libc::size_t,
    hot: *mut libc::c_void,
) -> libc::c_int {
    let [start, end] = unsafe { *hot.cast::<[usize; 2]>() };
    let unwind = unsafe { unwind_tables(&*info) };
    unsafe {
        each_read_only_range(info, |first, last, page| {
            let mut skips = [
                (start / page * page, end.next_multiple_of(page)),
                (unwind.0 / page * page, unwind.1.next_multiple_of(page)),
            ];
            skips.sort_unstable();
            let mut from = first;
            for (skip, resume) in skips.into_iter().chain([(last, last)]) {
                let to = skip.clamp(from, last);
                for at in (from..to).step_by(2 * SPLIT_PAGES * page) {
                    libc::madvise(
                        at as *mut libc::c_void,
                        (SPLIT_PAGES * page).min(to - at),
                        libc::MADV_DONTDUMP,
                    );
                }
                from = resume.clamp(from, last);
            }
            libc::madvise(
                first as *mut libc::c_void,
                last - first,
                libc::MADV_DONTNEED,
            );
        });
    }
    0
}

#[cfg(nanocode_text_order)]
unsafe fn unwind_tables(object: &libc::dl_phdr_info) -> (usize, usize) {
    let base = object.dlpi_addr as usize;
    let headers =
        unsafe { std::slice::from_raw_parts(object.dlpi_phdr, usize::from(object.dlpi_phnum)) };
    let Some(frames) = headers
        .iter()
        .find(|header| header.p_type == libc::PT_GNU_EH_FRAME)
        .map(|header| base + header.p_vaddr as usize)
    else {
        return (0, 0);
    };
    headers
        .iter()
        .filter(|header| header.p_type == libc::PT_LOAD)
        .map(|header| {
            let first = base + header.p_vaddr as usize;
            (first, first + header.p_filesz as usize)
        })
        .find(|&(first, end)| (first..end).contains(&frames))
        .map_or((0, 0), |(_, end)| (frames, end))
}

pub fn release_file_pages() {
    unsafe { libc::dl_iterate_phdr(Some(release_object), std::ptr::null_mut()) };
}

unsafe extern "C" fn release_object(
    info: *mut libc::dl_phdr_info,
    _: libc::size_t,
    _: *mut libc::c_void,
) -> libc::c_int {
    unsafe {
        each_read_only_range(info, |first, end, _| {
            libc::madvise(first as *mut libc::c_void, end - first, libc::MADV_DONTNEED);
        })
    };
    0
}

unsafe extern "C" fn split_object(
    info: *mut libc::dl_phdr_info,
    _: libc::size_t,
    _: *mut libc::c_void,
) -> libc::c_int {
    unsafe {
        each_read_only_range(info, |first, end, page| {
            for at in (first..end).step_by(2 * SPLIT_PAGES * page) {
                libc::madvise(
                    at as *mut libc::c_void,
                    (SPLIT_PAGES * page).min(end - at),
                    libc::MADV_RANDOM,
                );
            }
        })
    };
    0
}

unsafe fn each_read_only_range(
    info: *mut libc::dl_phdr_info,
    mut apply: impl FnMut(usize, usize, usize),
) {
    let info = unsafe { &*info };
    let vdso = unsafe { libc::getauxval(libc::AT_SYSINFO_EHDR) };
    if vdso != 0 && info.dlpi_addr == vdso {
        return;
    }
    let headers =
        unsafe { std::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum)) };
    if headers.iter().any(|header| {
        header.p_type == libc::PT_DYNAMIC
            && unsafe {
                relocates_text((info.dlpi_addr + header.p_vaddr) as *const libc::Elf64_Dyn)
            }
    }) {
        return;
    }
    let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .expect("the page size is positive");
    for header in headers
        .iter()
        .filter(|header| header.p_type == libc::PT_LOAD && header.p_flags & libc::PF_W == 0)
    {
        let start = (info.dlpi_addr + header.p_vaddr) as usize;
        let first = start.next_multiple_of(page);
        let end = (start + header.p_filesz as usize) / page * page;
        if end > first {
            apply(first, end, page);
        }
    }
}

const unsafe fn relocates_text(mut entry: *const libc::Elf64_Dyn) -> bool {
    loop {
        let item = unsafe { *entry };
        match item.d_tag {
            libc::DT_NULL => return false,
            libc::DT_TEXTREL => return true,
            libc::DT_FLAGS if item.d_val & libc::DF_TEXTREL != 0 => return true,
            _ => entry = unsafe { entry.add(1) },
        }
    }
}

pub fn exit(code: ExitCode) -> ! {
    match (0..=u8::MAX).find(|&status| ExitCode::from(status) == code) {
        Some(status) => std::process::exit(i32::from(status)),
        None => unsafe { libc::abort() },
    }
}
