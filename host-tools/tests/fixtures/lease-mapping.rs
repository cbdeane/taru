//! Disposable Linux guest helper for the protected-read lease test.
use std::ffi::{c_int, c_void};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::time::Duration;

unsafe extern "C" {
    fn mmap(
        address: *mut c_void,
        length: usize,
        protection: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(address: *mut c_void, length: usize) -> c_int;
}

fn main() -> io::Result<()> {
    let file = File::open(std::env::args_os().nth(1).expect("fixture path"))?;
    let length = usize::try_from(file.metadata()?.len()).map_err(io::Error::other)?;
    // SAFETY: the regular fixture is stable for the test; this creates a
    // private, read-only mapping of its full length at offset zero.
    let address = unsafe { mmap(std::ptr::null_mut(), length, 1, 2, file.as_raw_fd(), 0) };
    if address as usize == usize::MAX {
        return Err(io::Error::last_os_error());
    }
    drop(file);
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "mapped")?;
    stdout.flush()?;
    std::thread::sleep(Duration::from_secs(32));
    // SAFETY: the mapping is still live, immutable, and covers length bytes.
    let bytes = unsafe { std::slice::from_raw_parts(address.cast::<u8>(), length) };
    let result = stdout.write_all(bytes);
    // SAFETY: release the exact address and length obtained from mmap.
    unsafe { munmap(address, length) };
    result
}
