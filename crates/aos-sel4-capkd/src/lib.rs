//! CapStore dans l'invité seL4 : ABI C appelée par le PD `capkd` (glue Microkit).
//!
//! Microkit n'a pas de malloc : allocateur bump + `panic=abort` uniquement
//! pour `aarch64-unknown-none`. L'hôte (`cargo test`) utilise le heap std.

#![cfg_attr(target_os = "none", no_std)]

extern crate alloc;

use aos_caps::{CapId, CapStore, HolderId, Rights};
use core::cell::UnsafeCell;
use core::ffi::{c_char, CStr};

#[cfg(target_os = "none")]
mod bump {
    use core::alloc::{GlobalAlloc, Layout};
    use core::cell::UnsafeCell;
    use core::ptr::null_mut;

    const HEAP: usize = 128 * 1024;

    struct Bump {
        buf: UnsafeCell<[u8; HEAP]>,
        pos: UnsafeCell<usize>,
    }

    unsafe impl Sync for Bump {}

    #[global_allocator]
    static ALLOC: Bump = Bump {
        buf: UnsafeCell::new([0; HEAP]),
        pos: UnsafeCell::new(0),
    };

    unsafe impl GlobalAlloc for Bump {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let pos = &mut *self.pos.get();
            let align = layout.align().max(1);
            let aligned = (*pos + align - 1) & !(align - 1);
            let end = match aligned.checked_add(layout.size()) {
                Some(e) if e <= HEAP => e,
                _ => return null_mut(),
            };
            let ptr = (*self.buf.get()).as_mut_ptr().add(aligned);
            *pos = end;
            ptr
        }

        unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
    }
}

#[cfg(target_os = "none")]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    loop {}
}

struct StoreCell(UnsafeCell<Option<CapStore>>);

unsafe impl Sync for StoreCell {}

static STORE: StoreCell = StoreCell(UnsafeCell::new(None));

fn store() -> &'static mut CapStore {
    unsafe {
        let slot = &mut *STORE.0.get();
        slot.get_or_insert_with(CapStore::new)
    }
}

/// Réinitialise le magasin (appelé depuis `init` du PD).
#[no_mangle]
pub extern "C" fn aos_cap_init() {
    unsafe {
        *STORE.0.get() = Some(CapStore::new());
    }
}

/// Mint. Retourne l'id (>0) ou 0 si plein / objet invalide.
///
/// # Safety
/// `object` must be null or a readable NUL-terminated buffer valid for this call.
/// The caller must serialize access to the single-threaded CapStore.
#[no_mangle]
pub unsafe extern "C" fn aos_cap_mint(holder: u64, object: *const c_char, rights: u32) -> u64 {
    if object.is_null() {
        return 0;
    }
    let Ok(obj) = unsafe { CStr::from_ptr(object) }.to_str() else {
        return 0;
    };
    let s = store();
    if s.len() >= aos_sel4_abi::MAX_CAPS {
        return 0;
    }
    let r = Rights::from_bits_truncate(rights) | Rights::REVOKE;
    s.mint(HolderId(holder), obj, r, None, None, 0).0
}

/// Check. 0 = OK, 1 = DENIED (aligné sur `AOS_OK` / `AOS_DENIED`).
///
/// # Safety
/// As for aos_cap_mint, the caller provides a null or readable NUL-terminated
/// object pointer for this call and serializes access to the CapStore.
#[no_mangle]
pub unsafe extern "C" fn aos_cap_check(
    holder: u64,
    cap: u64,
    rights: u32,
    object: *const c_char,
) -> i32 {
    if object.is_null() {
        return aos_sel4_abi::DENIED as i32;
    }
    // capkd.c passes a NUL-terminated stack buffer for the duration of this call.
    let Ok(obj) = unsafe { CStr::from_ptr(object) }.to_str() else {
        return aos_sel4_abi::DENIED as i32;
    };
    let Some(required) = Rights::from_bits(rights) else {
        return aos_sel4_abi::DENIED as i32;
    };
    if store().allows_object(HolderId(holder), CapId(cap), required, obj) {
        aos_sel4_abi::OK as i32
    } else {
        aos_sel4_abi::DENIED as i32
    }
}

/// Revoke unitaire. 0 = OK, 1 = DENIED.
#[no_mangle]
pub extern "C" fn aos_cap_revoke(holder: u64, cap: u64) -> i32 {
    match store().revoke(HolderId(holder), CapId(cap)) {
        Ok(()) => aos_sel4_abi::OK as i32,
        Err(_) => aos_sel4_abi::DENIED as i32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::CStr;

    fn obj(s: &str) -> *const c_char {
        CStr::from_bytes_with_nul(s.as_bytes()).unwrap().as_ptr()
    }

    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn mint_check_revoke_via_abi_c() {
        let _guard = TEST_LOCK.lock().unwrap();
        // SAFETY: the lock serializes access and obj() uses string literals.
        unsafe {
            aos_cap_init();
            let path = obj("fs:/p4/gate.md\0");
            let id = aos_cap_mint(1, path, aos_sel4_abi::READ | aos_sel4_abi::WRITE);
            assert_ne!(id, 0);
            assert_eq!(aos_cap_check(1, id, aos_sel4_abi::READ, path), 0);
            assert_eq!(aos_cap_check(2, id, aos_sel4_abi::READ, path), 1);
            assert_eq!(aos_cap_check(1, id, 1 << 31, path), 1);
            assert_eq!(
                aos_cap_check(1, id, aos_sel4_abi::READ, obj("fs:/other\0")),
                1
            );
            assert_eq!(aos_cap_revoke(1, id), 0);
            assert_eq!(aos_cap_check(1, id, aos_sel4_abi::READ, path), 1);
        }
    }

    #[test]
    fn mint_refuse_au_plafond() {
        let _guard = TEST_LOCK.lock().unwrap();
        // SAFETY: the lock serializes access and obj() uses string literals.
        unsafe {
            aos_cap_init();
            let path = obj("fs:/x\0");
            for _ in 0..aos_sel4_abi::MAX_CAPS {
                assert_ne!(aos_cap_mint(1, path, aos_sel4_abi::READ), 0);
            }
            assert_eq!(aos_cap_mint(1, path, aos_sel4_abi::READ), 0);
        }
    }
}
