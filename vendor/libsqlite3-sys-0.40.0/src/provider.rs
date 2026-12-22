//! SQLCipher's crypto provider: AES-256-CBC, HMAC-SHA512, and PBKDF2 from the
//! RustCrypto crates, and the system's random generator. The file format is
//! SQLCipher 4's own, readable by any other build of it.

use core::ffi::{CStr, c_char, c_int, c_uchar, c_void};
use core::{ptr, slice};

use aes::Aes256;
use cbc::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha512;

const OK: c_int = crate::SQLITE_OK;
const ERROR: c_int = crate::SQLITE_ERROR;

const DECRYPT: c_int = 0;
const ENCRYPT: c_int = 1;
/// `SQLCIPHER_HMAC_SHA512` and `SQLCIPHER_PBKDF2_HMAC_SHA512`: SQLCipher 4's
/// defaults, and the only ones here.
const SHA512: c_int = 2;

const KEY_LEN: usize = 32;
const BLOCK_LEN: usize = 16;
const HMAC_LEN: usize = 64;

/// `struct sqlcipher_provider` in SQLCipher 4.20.
#[repr(C)]
pub struct Provider {
    init: extern "C" fn() -> c_int,
    shutdown: extern "C" fn(),
    get_provider_name: extern "C" fn(*mut c_void) -> *const c_char,
    add_random: extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int,
    random: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int,
    hmac: unsafe extern "C" fn(
        *mut c_void,
        c_int,
        *const c_uchar,
        c_int,
        *const c_uchar,
        c_int,
        *const c_uchar,
        c_int,
        *mut c_uchar,
    ) -> c_int,
    kdf: unsafe extern "C" fn(
        *mut c_void,
        c_int,
        *const c_uchar,
        c_int,
        *const c_uchar,
        c_int,
        c_int,
        c_int,
        *mut c_uchar,
    ) -> c_int,
    cipher: unsafe extern "C" fn(
        *mut c_void,
        c_int,
        *const c_uchar,
        c_int,
        *const c_uchar,
        *const c_uchar,
        c_int,
        *mut c_uchar,
    ) -> c_int,
    get_cipher: extern "C" fn(*mut c_void) -> *const c_char,
    get_key_sz: extern "C" fn(*mut c_void) -> c_int,
    get_iv_sz: extern "C" fn(*mut c_void) -> c_int,
    get_block_sz: extern "C" fn(*mut c_void) -> c_int,
    get_hmac_sz: extern "C" fn(*mut c_void, c_int) -> c_int,
    ctx_init: extern "C" fn(*mut *mut c_void) -> c_int,
    ctx_free: extern "C" fn(*mut *mut c_void) -> c_int,
    fips_status: extern "C" fn(*mut c_void) -> c_int,
    get_provider_version: extern "C" fn(*mut c_void) -> *const c_char,
    next: *mut Provider,
}

/// # Safety
/// `provider` points to memory for one `struct sqlcipher_provider`.
#[unsafe(no_mangle)]
unsafe extern "C" fn ratspeak_sqlcipher_provider(provider: *mut Provider) -> c_int {
    if provider.is_null() {
        return ERROR;
    }
    let ours = Provider {
        init,
        shutdown,
        get_provider_name: name,
        add_random,
        random,
        hmac,
        kdf,
        cipher,
        get_cipher: cipher_name,
        get_key_sz: key_len,
        get_iv_sz: block_len,
        get_block_sz: block_len,
        get_hmac_sz: hmac_len,
        ctx_init: no_context,
        ctx_free: no_context,
        fips_status,
        get_provider_version: version,
        next: ptr::null_mut(),
    };
    unsafe { provider.write(ours) };
    OK
}

/// `None` for a null pointer or a negative length.
unsafe fn input<'a>(data: *const c_uchar, len: c_int) -> Option<&'a [u8]> {
    let len = usize::try_from(len).ok()?;
    (!data.is_null()).then(|| unsafe { slice::from_raw_parts(data, len) })
}

unsafe fn output<'a>(data: *mut c_uchar, len: c_int) -> Option<&'a mut [u8]> {
    let len = usize::try_from(len).ok()?;
    (!data.is_null()).then(|| unsafe { slice::from_raw_parts_mut(data, len) })
}

fn status(done: Option<()>) -> c_int {
    if done.is_some() { OK } else { ERROR }
}

unsafe extern "C" fn random(_: *mut c_void, buffer: *mut c_void, len: c_int) -> c_int {
    let buffer = unsafe { output(buffer.cast(), len) };
    status(buffer.and_then(|buffer| getrandom::fill(buffer).ok()))
}

unsafe extern "C" fn hmac(
    _: *mut c_void,
    algorithm: c_int,
    key: *const c_uchar,
    key_len: c_int,
    first: *const c_uchar,
    first_len: c_int,
    second: *const c_uchar,
    second_len: c_int,
    out: *mut c_uchar,
) -> c_int {
    let done = (|| {
        if algorithm != SHA512 {
            return None;
        }
        let mut mac = Hmac::<Sha512>::new_from_slice(unsafe { input(key, key_len) }?).ok()?;
        mac.update(unsafe { input(first, first_len) }?);
        if !second.is_null() {
            mac.update(unsafe { input(second, second_len) }?);
        }
        let out = unsafe { output(out, HMAC_LEN as c_int) }?;
        out.copy_from_slice(&mac.finalize().into_bytes());
        Some(())
    })();
    status(done)
}

unsafe extern "C" fn kdf(
    _: *mut c_void,
    algorithm: c_int,
    pass: *const c_uchar,
    pass_len: c_int,
    salt: *const c_uchar,
    salt_len: c_int,
    rounds: c_int,
    key_len: c_int,
    key: *mut c_uchar,
) -> c_int {
    let done = (|| {
        let rounds = u32::try_from(rounds).ok().filter(|rounds| *rounds > 0)?;
        if algorithm != SHA512 {
            return None;
        }
        let pass = unsafe { input(pass, pass_len) }?;
        let salt = unsafe { input(salt, salt_len) }?;
        let key = unsafe { output(key, key_len) }?;
        pbkdf2::pbkdf2_hmac::<Sha512>(pass, salt, rounds, key);
        Some(())
    })();
    status(done)
}

unsafe extern "C" fn cipher(
    _: *mut c_void,
    mode: c_int,
    key: *const c_uchar,
    key_len: c_int,
    iv: *const c_uchar,
    data: *const c_uchar,
    len: c_int,
    out: *mut c_uchar,
) -> c_int {
    let done = (|| {
        let size = usize::try_from(len).ok()?;
        if data.is_null() || out.is_null() || !size.is_multiple_of(BLOCK_LEN) {
            return None;
        }
        let key = unsafe { input(key, key_len) }?;
        let iv = unsafe { input(iv, BLOCK_LEN as c_int) }?;
        // Copied first, so the two buffers may be one and the same.
        unsafe { ptr::copy(data, out, size) };
        let page = unsafe { output(out, len) }?;
        match mode {
            ENCRYPT => {
                cbc::Encryptor::<Aes256>::new_from_slices(key, iv)
                    .ok()?
                    .encrypt_padded::<NoPadding>(page, size)
                    .ok()?;
            }
            DECRYPT => {
                cbc::Decryptor::<Aes256>::new_from_slices(key, iv)
                    .ok()?
                    .decrypt_padded::<NoPadding>(page)
                    .ok()?;
            }
            _ => return None,
        }
        Some(())
    })();
    status(done)
}

extern "C" fn init() -> c_int {
    OK
}

extern "C" fn shutdown() {}

/// The system's generator takes no seed from us.
extern "C" fn add_random(_: *mut c_void, _: *const c_void, _: c_int) -> c_int {
    OK
}

extern "C" fn no_context(_: *mut *mut c_void) -> c_int {
    OK
}

extern "C" fn fips_status(_: *mut c_void) -> c_int {
    0
}

extern "C" fn name(_: *mut c_void) -> *const c_char {
    c"rustcrypto".as_ptr()
}

extern "C" fn version(_: *mut c_void) -> *const c_char {
    const VERSION: &CStr = c"aes 0.9, sha2 0.11";
    VERSION.as_ptr()
}

extern "C" fn cipher_name(_: *mut c_void) -> *const c_char {
    c"aes-256-cbc".as_ptr()
}

extern "C" fn key_len(_: *mut c_void) -> c_int {
    KEY_LEN as c_int
}

extern "C" fn block_len(_: *mut c_void) -> c_int {
    BLOCK_LEN as c_int
}

extern "C" fn hmac_len(_: *mut c_void, algorithm: c_int) -> c_int {
    if algorithm == SHA512 {
        HMAC_LEN as c_int
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(mode: c_int, key: &[u8], iv: &[u8], data: &[u8]) -> (c_int, Vec<u8>) {
        let mut out = vec![0; data.len()];
        let code = unsafe {
            cipher(
                ptr::null_mut(),
                mode,
                key.as_ptr(),
                key.len() as c_int,
                iv.as_ptr(),
                data.as_ptr(),
                data.len() as c_int,
                out.as_mut_ptr(),
            )
        };
        (code, out)
    }

    // NIST SP 800-38A, F.2.5 and F.2.6.
    #[test]
    fn aes_256_cbc_matches_nist() {
        let key = hex::decode("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4")
            .unwrap();
        let iv = hex::decode("000102030405060708090a0b0c0d0e0f").unwrap();
        let plain = hex::decode(
            "6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51\
             30c81c46a35ce411e5fbc1191a0a52eff69f2445df4f9b17ad2b417be66c3710",
        )
        .unwrap();
        let sealed = hex::decode(
            "f58c4c04d6e5f1ba779eabfb5f7bfbd69cfc4e967edb808d679f777bc6702c7d\
             39f23369a9d9bacfa530e26304231461b2eb05e2c39be9fcda6c19078c6a9d1b",
        )
        .unwrap();
        assert_eq!(run(ENCRYPT, &key, &iv, &plain), (OK, sealed.clone()));
        assert_eq!(run(DECRYPT, &key, &iv, &sealed), (OK, plain.clone()));

        let mut page = plain;
        let code = unsafe {
            cipher(
                ptr::null_mut(),
                ENCRYPT,
                key.as_ptr(),
                32,
                iv.as_ptr(),
                page.as_ptr(),
                page.len() as c_int,
                page.as_mut_ptr(),
            )
        };
        assert_eq!((code, page), (OK, sealed), "in place");
    }

    #[test]
    fn a_wrong_size_is_refused() {
        assert_eq!(run(ENCRYPT, &[0; 16], &[0; 16], &[0; 32]).0, ERROR);
        assert_eq!(run(ENCRYPT, &[0; 32], &[0; 16], &[0; 33]).0, ERROR);
        assert_eq!(run(9, &[0; 32], &[0; 16], &[0; 32]).0, ERROR);
    }

    // RFC 4231, test case 2, its data split in two.
    #[test]
    fn hmac_sha512_matches_the_rfc() {
        let (first, second) = (b"what do ya want ", b"for nothing?");
        let mut out = [0; HMAC_LEN];
        let mut mac = |algorithm| unsafe {
            hmac(
                ptr::null_mut(),
                algorithm,
                b"Jefe".as_ptr(),
                4,
                first.as_ptr(),
                first.len() as c_int,
                second.as_ptr(),
                second.len() as c_int,
                out.as_mut_ptr(),
            )
        };
        assert_eq!(mac(0), ERROR);
        assert_eq!(mac(SHA512), OK);
        assert_eq!(
            hex::encode(out),
            "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea250554\
             9758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
        );
    }

    #[test]
    fn pbkdf2_matches_a_known_answer() {
        let mut key = [0; 64];
        let code = unsafe {
            kdf(
                ptr::null_mut(),
                SHA512,
                b"password".as_ptr(),
                8,
                b"salt".as_ptr(),
                4,
                2,
                64,
                key.as_mut_ptr(),
            )
        };
        assert_eq!(code, OK);
        assert_eq!(
            hex::encode(key),
            "e1d9c16aa681708a45f5c7c4e215ceb66e011a2e9f0040713f18aefdb866d53c\
             f76cab2868a39b9f7840edce4fef5a82be67335c77a6068e04112754f27ccf4e"
        );
    }

    #[test]
    fn random_fills_the_buffer() {
        let mut buffer = [0u8; 64];
        let code = unsafe { random(ptr::null_mut(), buffer.as_mut_ptr().cast(), 64) };
        assert_eq!(code, OK);
        assert_ne!(buffer, [0; 64]);
    }
}
