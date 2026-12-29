//! GPUI tries each DXGI adapter until D3D11 device creation succeeds.
//! Resolve the executable's device creation import at link time so we can
//! decline non-selected adapters without changing the renderer or OS settings.
use std::{ffi::c_void, ptr::null_mut, sync::OnceLock};
type Ptr = *mut c_void;
type CreateDevice = unsafe extern "system" fn(
    Ptr,
    u32,
    Ptr,
    u32,
    *const u32,
    u32,
    u32,
    *mut Ptr,
    *mut u32,
    *mut Ptr,
) -> i32;
#[link(name = "d3d11")]
unsafe extern "system" {
    fn D3D11CreateDeviceAndSwapChain(
        adapter: Ptr,
        driver: u32,
        module: Ptr,
        flags: u32,
        levels: *const u32,
        count: u32,
        sdk: u32,
        description: Ptr,
        swap_chain: *mut Ptr,
        device: *mut Ptr,
        level: *mut u32,
        context: *mut Ptr,
    ) -> i32;
}
#[link(name = "dxgi")]
unsafe extern "system" {
    fn CreateDXGIFactory1(iid: *const u128, factory: *mut Ptr) -> i32;
}
// Windows GUIDs have three little-endian fields followed by eight bytes.
const FACTORY6: u128 = 0x171d0a0a90773cb0_44a9_ff09_c1b6694f;
const ADAPTER: u128 = 0xc04d53e8989714bd_4ccf_12ac_2411e7e1;
#[repr(C)]
#[derive(Default)]
struct Description {
    name: [[u16; 32]; 4],
    vendor: u32,
    device: u32,
    subsystem: u32,
    revision: u32,
    dedicated_video: usize,
    dedicated_system: usize,
    shared: usize,
    luid: [u32; 2],
}
struct Interface(Ptr);
impl Interface {
    // SAFETY: callers use the documented slot and ABI of the acquired COM interface.
    unsafe fn slot(&self, index: usize) -> Ptr {
        unsafe { *(*(self.0 as *const *const Ptr)).add(index) }
    }
}
impl Drop for Interface {
    fn drop(&mut self) {
        // SAFETY: IUnknown::Release consumes our one owned reference.
        unsafe {
            let release: unsafe extern "system" fn(Ptr) -> u32 = std::mem::transmute(self.slot(2));
            release(self.0);
        }
    }
}
unsafe fn luid(adapter: Ptr) -> Option<[u32; 2]> {
    let mut desc = Description::default();
    // SAFETY: IDXGIAdapter::GetDesc writes one DXGI_ADAPTER_DESC.
    unsafe {
        let borrowed = std::mem::ManuallyDrop::new(Interface(adapter));
        let get: unsafe extern "system" fn(Ptr, *mut Description) -> i32 =
            std::mem::transmute(borrowed.slot(8));
        (get(adapter, &mut desc) >= 0).then_some(desc.luid)
    }
}
static TARGET: OnceLock<[u32; 2]> = OnceLock::new();
pub fn select(preference: &str) -> bool {
    let mut factory = null_mut();
    let mut adapter = null_mut();
    // SAFETY: CreateDXGIFactory1 and the two enumeration calls return owned
    // references to the requested interfaces on success. No COM pointer escapes.
    unsafe {
        if CreateDXGIFactory1(&FACTORY6, &mut factory) < 0 {
            return false;
        }
        let f = Interface(factory);
        let hr = if preference == "warp" {
            let warp: unsafe extern "system" fn(Ptr, *const u128, *mut Ptr) -> i32 =
                std::mem::transmute(f.slot(27));
            warp(factory, &ADAPTER, &mut adapter)
        } else {
            let enumerate: unsafe extern "system" fn(Ptr, u32, u32, *const u128, *mut Ptr) -> i32 =
                std::mem::transmute(f.slot(29));
            enumerate(
                factory,
                0,
                if preference == "igpu" { 1 } else { 2 },
                &ADAPTER,
                &mut adapter,
            )
        };
        if hr < 0 {
            return false;
        }
        let a = Interface(adapter);
        luid(a.0).is_some_and(|id| TARGET.set(id).is_ok())
    }
}
// SAFETY: this immutable pointer matches the Windows x64 D3D11CreateDevice
// import ABI. It is linked only into this executable, never installed at runtime.
#[unsafe(export_name = "__imp_D3D11CreateDevice")]
static CREATE: CreateDevice = create;
unsafe extern "system" fn create(
    adapter: Ptr,
    driver: u32,
    module: Ptr,
    flags: u32,
    levels: *const u32,
    count: u32,
    sdk: u32,
    device: *mut Ptr,
    level: *mut u32,
    context: *mut Ptr,
) -> i32 {
    // SAFETY: non-null adapters supplied by D3D11 callers implement IDXGIAdapter.
    if !adapter.is_null()
        && let Some(target) = TARGET.get()
        && unsafe { luid(adapter) } != Some(*target)
    {
        return 0x887A0004u32 as i32; // DXGI_ERROR_UNSUPPORTED
    }
    // SAFETY: forward the original arguments unchanged. Both optional swap
    // chain parameters are null for a device-only request.
    unsafe {
        D3D11CreateDeviceAndSwapChain(
            adapter,
            driver,
            module,
            flags,
            levels,
            count,
            sdk,
            null_mut(),
            null_mut(),
            device,
            level,
            context,
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn software_device_without_window() {
        assert!(select("warp"));
        let mut factory = null_mut();
        // SAFETY: acquire owned DXGI references, enumerate the same adapters
        // as GPUI, and request a device with no swap chain or presentation.
        unsafe {
            assert!(CreateDXGIFactory1(&FACTORY6, &mut factory) >= 0);
            let f = Interface(factory);
            let enumerate: unsafe extern "system" fn(Ptr, u32, *mut Ptr) -> i32 =
                std::mem::transmute(f.slot(7));
            for index in 0.. {
                let mut adapter = null_mut();
                assert!(
                    enumerate(factory, index, &mut adapter) >= 0,
                    "WARP adapter missing"
                );
                let a = Interface(adapter);
                let mut device = null_mut();
                let mut context = null_mut();
                let hr = CREATE(
                    a.0,
                    0,
                    null_mut(),
                    32,
                    [0xb100, 0xb000, 0xa100].as_ptr(),
                    3,
                    7,
                    &mut device,
                    null_mut(),
                    &mut context,
                );
                if hr >= 0 {
                    let _device = Interface(device);
                    let _context = Interface(context);
                    assert_eq!(luid(a.0).as_ref(), TARGET.get());
                    return;
                }
                assert_ne!(
                    luid(a.0).as_ref(),
                    TARGET.get(),
                    "WARP creation failed {hr:x}"
                );
            }
        }
    }
}
