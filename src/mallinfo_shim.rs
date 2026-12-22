//! A `mallinfo` that can't report negative sizes, for Chromium's memory
//! dumps.
//!
//! CEF on Linux leaves `malloc` to glibc, so Chromium's
//! `base::trace_event::MallocDumpProvider::OnMemoryDump` reads the heap with
//! glibc's `mallinfo()`, whose fields are `int`, and `CHECK`s that
//! `arena + hblkhd` and `uordblks` are not negative. The browser process is
//! the app's own executable, so the app's allocations share that heap: once
//! it passes 2 GiB the fields wrap negative and the next periodic dump, on
//! Chromium's `MemoryInfra` thread, ends the app with SIGILL.
//!
//! This `mallinfo` reads glibc's 64-bit `mallinfo2` instead and saturates,
//! keeping `arena + hblkhd` within `int`. The numbers only feed memory
//! metrics. It replaces glibc's only if the executable exports it:
//! link the app with `-Wl,--export-dynamic-symbol=mallinfo` (a dependency's
//! build script can't add that for it). [`verify`] tells whether it took.

use std::ffi::c_int;

const MAX: usize = c_int::MAX as usize;

/// glibc's `mallinfo`, but saturating instead of wrapping past 2 GiB.
#[unsafe(no_mangle)]
pub extern "C" fn mallinfo() -> libc::mallinfo {
    // SAFETY: mallinfo2 takes no arguments and only reads the heap's state.
    saturate(&unsafe { libc::mallinfo2() })
}

fn clamp(value: usize, max: usize) -> c_int {
    value.min(max) as c_int
}

/// `m2`'s fields as `int`s, each at most `INT_MAX`, with `arena + hblkhd`
/// at most `INT_MAX` too (Chromium adds them up as `int`s).
fn saturate(m2: &libc::mallinfo2) -> libc::mallinfo {
    let arena = clamp(m2.arena, MAX);
    libc::mallinfo {
        arena,
        ordblks: clamp(m2.ordblks, MAX),
        smblks: clamp(m2.smblks, MAX),
        hblks: clamp(m2.hblks, MAX),
        hblkhd: clamp(m2.hblkhd, MAX - arena as usize),
        usmblks: clamp(m2.usmblks, MAX),
        fsmblks: clamp(m2.fsmblks, MAX),
        uordblks: clamp(m2.uordblks, MAX),
        fordblks: clamp(m2.fordblks, MAX),
        keepcost: clamp(m2.keepcost, MAX),
    }
}

/// Whether the process's `mallinfo` is this one, so the dynamic linker
/// hands it to `libcef.so`.
pub(crate) fn verify() -> bool {
    // SAFETY: looks a symbol up by a NUL-terminated name.
    let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"mallinfo".as_ptr()) };
    std::ptr::eq(found.cast_const().cast::<()>(), mallinfo as *const ())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: usize = 1 << 30;

    fn info(arena: usize, hblkhd: usize, uordblks: usize) -> libc::mallinfo2 {
        libc::mallinfo2 {
            arena,
            ordblks: 3,
            smblks: 0,
            hblks: 2,
            hblkhd,
            usmblks: 0,
            fsmblks: 0,
            uordblks,
            fordblks: 7,
            keepcost: 9,
        }
    }

    fn non_negative(m: &libc::mallinfo) {
        for field in [
            m.arena, m.ordblks, m.smblks, m.hblks, m.hblkhd, m.usmblks, m.fsmblks, m.uordblks,
            m.fordblks, m.keepcost,
        ] {
            assert!(field >= 0, "{field}");
        }
        assert!(m.arena.checked_add(m.hblkhd).is_some_and(|sum| sum >= 0));
    }

    #[test]
    fn small_heaps_pass_through() {
        let m = saturate(&info(1000, 2000, 1500));
        assert_eq!((m.arena, m.hblkhd, m.uordblks), (1000, 2000, 1500));
        assert_eq!((m.ordblks, m.hblks, m.fordblks, m.keepcost), (3, 2, 7, 9));
        non_negative(&m);
    }

    #[test]
    fn a_heap_past_2_gib_saturates() {
        let m = saturate(&info(3 * GIB, 0, 3 * GIB));
        assert_eq!(m.arena, c_int::MAX);
        assert_eq!(m.hblkhd, 0);
        assert_eq!(m.uordblks, c_int::MAX);
        non_negative(&m);
    }

    #[test]
    fn arena_and_mapped_chunks_add_up_within_int() {
        let m = saturate(&info(GIB + GIB / 2, GIB, 2 * GIB));
        assert_eq!(m.arena as usize, GIB + GIB / 2);
        assert_eq!(m.arena + m.hblkhd, c_int::MAX);
        non_negative(&m);
    }

    #[test]
    fn the_largest_values_stay_non_negative() {
        non_negative(&saturate(&info(usize::MAX, usize::MAX, usize::MAX)));
    }
}
