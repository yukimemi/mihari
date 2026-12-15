use std::sync::LazyLock;

unsafe extern "C" {
    fn mihari_media_foundation_available() -> std::ffi::c_int;
}

pub(crate) fn available() -> bool {
    static AVAILABLE: LazyLock<bool> = LazyLock::new(|| {
        // SAFETY: Only this call initializes the delay-load table. The C shim
        // handles missing DLLs and entry points before any decoder can be enabled.
        unsafe { mihari_media_foundation_available() != 0 }
    });
    *AVAILABLE
}
