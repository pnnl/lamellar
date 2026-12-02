//! Calls `xpmem_version()` and, if `/dev/xpmem` exists, exports a buffer, gets/attaches it in the same process and
//! reads it back. Skips (exit 0) when XPMEM is not available on this node.
use lamellar_xpmem_sys::*;
use std::ffi::c_void;

fn main() {
    let v = unsafe { xpmem_version() };
    println!("xpmem_version() = {v:#x}");
    if v < 0 || !std::path::Path::new("/dev/xpmem").exists() {
        println!("SKIP: /dev/xpmem not present / XPMEM unusable on this node");
        return;
    }
    let page = unsafe { libc_pagesize() };
    let mut buf = vec![0u8; 2 * page];
    let base = (buf.as_mut_ptr() as usize + page - 1) & !(page - 1); // page aligned inside buf
    let data = base as *mut u64;
    unsafe { data.write(0xfeed_beef_u64) };
    unsafe {
        let segid = xpmem_make(
            base as *mut c_void,
            page,
            XPMEM_PERMIT_MODE as i32,
            0o600 as usize as *mut c_void,
        );
        assert!(segid != -1, "xpmem_make failed");
        let apid = xpmem_get(
            segid,
            XPMEM_RDWR as i32,
            XPMEM_PERMIT_MODE as i32,
            0o600 as usize as *mut c_void,
        );
        assert!(apid != -1, "xpmem_get failed");
        let mut addr = xpmem_addr { apid, offset: 0 };
        let att = xpmem_attach(addr, page, std::ptr::null_mut());
        assert!(att as isize != -1, "xpmem_attach failed");
        let got = (att as *const u64).read_volatile();
        assert_eq!(got, 0xfeed_beef);
        (att as *mut u64).add(1).write_volatile(42); // visible through the original mapping
        assert_eq!(data.add(1).read_volatile(), 42);
        addr.offset = 0;
        assert_eq!(xpmem_detach(att), 0);
        assert_eq!(xpmem_release(apid), 0);
        assert_eq!(xpmem_remove(segid), 0);
    }
    println!("OK: make/get/attach/read-back succeeded");
}

unsafe fn libc_pagesize() -> usize {
    unsafe {
        unsafe extern "C" {
            fn getpagesize() -> i32;
        }
        getpagesize() as usize
    }
}
