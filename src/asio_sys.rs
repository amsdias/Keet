//! The ASIO driver interface (Windows x64), written by hand from Steinberg's
//! ASIO SDK 2.3.3 (`asio.h`, `iasiodrv.h`; the SDK is GPLv3 as well as
//! proprietary, and Keet's AGPL-3.0 combines with GPLv3). Nothing from the
//! SDK is needed to build.
//!
//! A driver is an in-process COM object listed under `HKLM\SOFTWARE\ASIO`;
//! its interface is IUnknown plus the methods of `AsioVtbl`, in that order.
//! On x64 a C++ virtual call is the platform's one calling convention with
//! `this` first, so the vtable is plain `extern "system"` functions.

use std::ffi::c_void;

use windows_sys::core::GUID;

// ASIOError (asio.h).
pub const ASE_OK: i32 = 0;
/// `future()`'s success: NOT `ASE_OK`.
pub const ASE_SUCCESS: i32 = 0x3f48_47a0;
#[cfg_attr(not(test), allow(dead_code))]
pub const ASE_NOT_PRESENT: i32 = -1000;

// `future()` selectors and I/O formats (asio.h).
pub const K_ASIO_CAN_DO_IO_FORMAT: i32 = 0x2311_2004;
pub const K_ASIO_SET_IO_FORMAT: i32 = 0x2311_1961;
pub const K_ASIO_PCM_FORMAT: i32 = 0;
pub const K_ASIO_DSD_FORMAT: i32 = 1;

/// `ASIOBufferInfo`.
#[repr(C)]
pub struct AsioBufferInfo {
    pub is_input: i32,
    pub channel_num: i32,
    pub buffers: [*mut c_void; 2],
}

/// `ASIOChannelInfo`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AsioChannelInfo {
    pub channel: i32,
    pub is_input: i32,
    pub is_active: i32,
    pub channel_group: i32,
    pub sample_type: i32,
    pub name: [u8; 32],
}

/// `ASIOCallbacks`: plain C function pointers.
#[repr(C)]
pub struct AsioCallbacks {
    pub buffer_switch: extern "C" fn(index: i32, direct: i32),
    pub sample_rate_did_change: extern "C" fn(rate: f64),
    pub asio_message: extern "C" fn(selector: i32, value: i32, message: *mut c_void, opt: *mut f64) -> i32,
    pub buffer_switch_time_info: extern "C" fn(params: *mut c_void, index: i32, direct: i32) -> *mut c_void,
}

/// `ASIOIoFormat`.
#[repr(C)]
pub struct AsioIoFormat {
    pub format_type: i32,
    pub future: [u8; 508],
}

impl AsioIoFormat {
    pub fn new(format_type: i32) -> Self {
        Self { format_type, future: [0; 508] }
    }
}

type This = *mut c_void;

/// IUnknown, then IASIO (iasiodrv.h), in declaration order.
#[repr(C)]
pub struct AsioVtbl {
    pub query_interface: unsafe extern "system" fn(This, *const GUID, *mut *mut c_void) -> i32,
    pub add_ref: unsafe extern "system" fn(This) -> u32,
    pub release: unsafe extern "system" fn(This) -> u32,
    pub init: unsafe extern "system" fn(This, *mut c_void) -> i32,
    pub get_driver_name: unsafe extern "system" fn(This, *mut u8),
    pub get_driver_version: unsafe extern "system" fn(This) -> i32,
    pub get_error_message: unsafe extern "system" fn(This, *mut u8),
    pub start: unsafe extern "system" fn(This) -> i32,
    pub stop: unsafe extern "system" fn(This) -> i32,
    pub get_channels: unsafe extern "system" fn(This, *mut i32, *mut i32) -> i32,
    pub get_latencies: unsafe extern "system" fn(This, *mut i32, *mut i32) -> i32,
    pub get_buffer_size: unsafe extern "system" fn(This, *mut i32, *mut i32, *mut i32, *mut i32) -> i32,
    pub can_sample_rate: unsafe extern "system" fn(This, f64) -> i32,
    pub get_sample_rate: unsafe extern "system" fn(This, *mut f64) -> i32,
    pub set_sample_rate: unsafe extern "system" fn(This, f64) -> i32,
    pub get_clock_sources: unsafe extern "system" fn(This, *mut c_void, *mut i32) -> i32,
    pub set_clock_source: unsafe extern "system" fn(This, i32) -> i32,
    pub get_sample_position: unsafe extern "system" fn(This, *mut i64, *mut i64) -> i32,
    pub get_channel_info: unsafe extern "system" fn(This, *mut AsioChannelInfo) -> i32,
    pub create_buffers: unsafe extern "system" fn(This, *mut AsioBufferInfo, i32, i32, *const AsioCallbacks) -> i32,
    pub dispose_buffers: unsafe extern "system" fn(This) -> i32,
    pub control_panel: unsafe extern "system" fn(This) -> i32,
    pub future: unsafe extern "system" fn(This, i32, *mut c_void) -> i32,
    pub output_ready: unsafe extern "system" fn(This) -> i32,
}

/// The drivers installed: `HKLM\SOFTWARE\ASIO\<name>`, value `CLSID`.
pub fn installed_drivers() -> Vec<(String, GUID)> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Com::CLSIDFromString;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ,
    };
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let mut out = Vec::new();
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: plain registry calls on buffers owned here; the key is closed below.
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide("SOFTWARE\\ASIO").as_ptr(), 0, KEY_READ, &mut key) != ERROR_SUCCESS {
            return out;
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let r = RegEnumKeyExW(
                key,
                i,
                name.as_mut_ptr(),
                &mut len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if r != ERROR_SUCCESS {
                break;
            }
            let mut clsid = [0u16; 64];
            let mut bytes = (clsid.len() * 2) as u32;
            let got = RegGetValueW(
                key,
                name.as_ptr(),
                wide("CLSID").as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                clsid.as_mut_ptr().cast(),
                &mut bytes,
            );
            let mut guid: GUID = std::mem::zeroed();
            if got == ERROR_SUCCESS && CLSIDFromString(clsid.as_ptr(), &mut guid) == 0 {
                out.push((String::from_utf16_lossy(&name[..len as usize]), guid));
            }
        }
        RegCloseKey(key);
    }
    out
}

/// C string from a fixed buffer.
fn c_text(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim().to_string()
}

/// One loaded driver. Every call must come from the thread that created it
/// (`asio_out`'s driver thread): `Send`, never `Sync`.
pub struct Driver(*mut *const AsioVtbl);

// SAFETY: moved to the driver thread once and used only there.
unsafe impl Send for Driver {}

impl Driver {
    /// Create the driver `clsid` names (COM must be initialised on this
    /// thread). ASIO uses the CLSID as the interface id too.
    ///
    /// # Safety
    /// Loads and runs third-party code in this process.
    pub unsafe fn create(clsid: &GUID) -> Result<Driver, String> {
        use windows_sys::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
        let mut p: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { CoCreateInstance(clsid, std::ptr::null_mut(), CLSCTX_INPROC_SERVER, clsid, &mut p) };
        if hr != 0 || p.is_null() {
            return Err(format!("the ASIO driver could not be created (0x{:08X})", hr as u32));
        }
        Ok(Driver(p.cast()))
    }

    /// Wrap an object with the IASIO layout (the tests' fake driver).
    ///
    /// # Safety
    /// `p` must point at a pointer to a valid `AsioVtbl`, owned by the result.
    #[cfg(test)]
    pub unsafe fn from_raw(p: *mut *const AsioVtbl) -> Driver {
        Driver(p)
    }

    fn vt(&self) -> &AsioVtbl {
        // SAFETY: `self.0` points at the object, whose first field is its vtable.
        unsafe { &**self.0 }
    }

    fn this(&self) -> This {
        self.0.cast()
    }

    /// `init`: false = the driver could not start (see `error_message`).
    pub fn init(&self) -> bool {
        // SAFETY: a valid driver; no system handle is needed on Windows.
        unsafe { (self.vt().init)(self.this(), std::ptr::null_mut()) != 0 }
    }

    pub fn error_message(&self) -> String {
        let mut b = [0u8; 256];
        // SAFETY: the SDK sizes the message at 124 bytes; 256 leaves room.
        unsafe { (self.vt().get_error_message)(self.this(), b.as_mut_ptr()) };
        c_text(&b)
    }

    pub fn start(&self) -> i32 {
        // SAFETY: a valid driver.
        unsafe { (self.vt().start)(self.this()) }
    }

    pub fn stop(&self) -> i32 {
        // SAFETY: a valid driver.
        unsafe { (self.vt().stop)(self.this()) }
    }

    /// (inputs, outputs).
    pub fn channels(&self) -> Result<(i32, i32), i32> {
        let (mut i, mut o) = (0, 0);
        // SAFETY: a valid driver; out-pointers to locals.
        let r = unsafe { (self.vt().get_channels)(self.this(), &mut i, &mut o) };
        if r == ASE_OK { Ok((i, o)) } else { Err(r) }
    }

    /// (min, max, preferred, granularity).
    pub fn buffer_size(&self) -> Result<(i32, i32, i32, i32), i32> {
        let (mut a, mut b, mut c, mut d) = (0, 0, 0, 0);
        // SAFETY: a valid driver; out-pointers to locals.
        let r = unsafe { (self.vt().get_buffer_size)(self.this(), &mut a, &mut b, &mut c, &mut d) };
        if r == ASE_OK { Ok((a, b, c, d)) } else { Err(r) }
    }

    pub fn can_sample_rate(&self, rate: f64) -> bool {
        // SAFETY: a valid driver.
        unsafe { (self.vt().can_sample_rate)(self.this(), rate) == ASE_OK }
    }

    pub fn sample_rate(&self) -> Option<f64> {
        let mut r = 0.0;
        // SAFETY: a valid driver; out-pointer to a local.
        (unsafe { (self.vt().get_sample_rate)(self.this(), &mut r) } == ASE_OK).then_some(r)
    }

    pub fn set_sample_rate(&self, rate: f64) -> i32 {
        // SAFETY: a valid driver.
        unsafe { (self.vt().set_sample_rate)(self.this(), rate) }
    }

    pub fn channel_info(&self, channel: i32, is_input: bool) -> Result<AsioChannelInfo, i32> {
        let mut info = AsioChannelInfo {
            channel,
            is_input: is_input as i32,
            is_active: 0,
            channel_group: 0,
            sample_type: 0,
            name: [0; 32],
        };
        // SAFETY: a valid driver; the struct is ours.
        let r = unsafe { (self.vt().get_channel_info)(self.this(), &mut info) };
        if r == ASE_OK { Ok(info) } else { Err(r) }
    }

    /// # Safety
    /// `callbacks` must outlive the buffers (until `dispose_buffers`).
    pub unsafe fn create_buffers(&self, infos: &mut [AsioBufferInfo], size: i32, callbacks: &AsioCallbacks) -> i32 {
        // SAFETY: a valid driver; `infos` is ours, the callbacks outlive the buffers (caller).
        unsafe { (self.vt().create_buffers)(self.this(), infos.as_mut_ptr(), infos.len() as i32, size, callbacks) }
    }

    pub fn dispose_buffers(&self) -> i32 {
        // SAFETY: a valid driver.
        unsafe { (self.vt().dispose_buffers)(self.this()) }
    }

    /// `future(selector, opt)`: success is `ASE_SUCCESS`, not `ASE_OK`.
    pub fn future(&self, selector: i32, opt: *mut c_void) -> i32 {
        // SAFETY: a valid driver; `opt` is what the selector expects (caller).
        unsafe { (self.vt().future)(self.this(), selector, opt) }
    }

    /// Switch the driver between PCM and DSD (`K_ASIO_*_FORMAT`).
    pub fn set_io_format(&self, format: i32) -> i32 {
        let mut f = AsioIoFormat::new(format);
        self.future(K_ASIO_SET_IO_FORMAT, (&mut f as *mut AsioIoFormat).cast())
    }

    /// Whether the driver can switch to `format`.
    pub fn can_do_io_format(&self, format: i32) -> bool {
        let mut f = AsioIoFormat::new(format);
        self.future(K_ASIO_CAN_DO_IO_FORMAT, (&mut f as *mut AsioIoFormat).cast()) == ASE_SUCCESS
    }

}

impl Drop for Driver {
    fn drop(&mut self) {
        // SAFETY: the reference this wrapper owns.
        unsafe { (self.vt().release)(self.this()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_structs_have_the_sdk_layout() {
        assert_eq!(std::mem::size_of::<AsioBufferInfo>(), 24);
        assert_eq!(std::mem::offset_of!(AsioBufferInfo, buffers), 8);
        assert_eq!(std::mem::size_of::<AsioChannelInfo>(), 52);
        assert_eq!(std::mem::size_of::<AsioIoFormat>(), 512);
        assert_eq!(std::mem::size_of::<AsioVtbl>(), 24 * std::mem::size_of::<usize>());
    }

    #[test]
    fn listing_drivers_never_panics() {
        let _ = installed_drivers();
    }
}
