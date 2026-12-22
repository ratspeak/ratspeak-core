//! Face ID, Touch ID, and fingerprints: proof for the app's lock. Each app
//! has a signing key in the device's secure hardware, one for both on an
//! iPhone, which uses it only for a face or finger enrolled when it was made. The host checks what it
//! signs, so a page that claims a match opens nothing.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use tauri::AppHandle;

use crate::error::ShellError;

/// Why there is no signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum Refusal {
    Cancelled,
    /// A face or finger was added or removed, or the key is gone.
    Changed,
    /// Too many tries, or the hardware did not answer.
    Unavailable,
}

impl From<Refusal> for ShellError {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Cancelled => Self::new("cancelled", "Cancelled."),
            Refusal::Changed => Self::new(
                "biometry_changed",
                "Your enrolled faces or fingerprints changed. Enter your passcode.",
            ),
            Refusal::Unavailable => Self::new(
                "biometry_unavailable",
                "That didn’t work. Enter your passcode.",
            ),
        }
    }
}

async fn apart<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ShellError> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|_| Refusal::Unavailable.into())
}

/// What this device unlocks with, if anything is enrolled, and this app's key.
#[tauri::command]
pub async fn biometry(app: AppHandle) -> Result<Value, ShellError> {
    apart(move || match platform::kind() {
        Some(kind) => {
            json!({ "kind": kind, "key": platform::key(&app).map(|key| BASE64.encode(key)) })
        }
        None => json!({ "kind": null, "key": null }),
    })
    .await
}

/// Make this app's key anew; its public half is what the host keeps.
#[tauri::command]
pub async fn biometry_enroll(app: AppHandle) -> Result<Value, ShellError> {
    let key = apart(move || platform::enroll(&app)).await??;
    Ok(json!({ "key": BASE64.encode(key) }))
}

/// Ask for the face or finger and sign the host's challenge.
#[tauri::command]
pub async fn biometry_sign(app: AppHandle, challenge: String) -> Result<Value, ShellError> {
    let challenge = BASE64
        .decode(challenge)
        .map_err(|_| ShellError::bad_request("Not a challenge"))?;
    let proof = [ratspeak_common::APP_LOCK_PROOF, &challenge].concat();
    let (key, signature) = apart(move || {
        let signed = platform::sign(&app, &proof);
        if signed == Err(Refusal::Changed) {
            platform::forget(&app);
        }
        signed
    })
    .await??;
    Ok(json!({ "key": BASE64.encode(key), "signature": BASE64.encode(signature) }))
}

#[tauri::command]
pub async fn biometry_forget(app: AppHandle) -> Result<(), ShellError> {
    apart(move || platform::forget(&app)).await
}

/// Whether the app switcher shows a plain cover in place of this app.
#[tauri::command]
pub fn cover_in_switcher(app: AppHandle, on: bool) {
    #[cfg(target_os = "ios")]
    let _ = app.run_on_main_thread(move || cover::set(on));
    #[cfg(target_os = "android")]
    {
        let _ = app;
        crate::android_host::cover_in_switcher(on);
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let _ = (app, on);
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod platform {
    use std::sync::mpsc;
    use std::time::Duration;

    use block2::RcBlock;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::data::CFData;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::error::CFError;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;
    use security_framework_sys::access_control::{
        SecAccessControlCreateWithFlags, kSecAccessControlBiometryCurrentSet,
        kSecAccessControlPrivateKeyUsage, kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
    };
    use security_framework_sys::base::{SecAccessControlRef, SecKeyRef};
    use security_framework_sys::item::{
        kSecAttrAccessControl, kSecAttrIsPermanent, kSecAttrKeySizeInBits, kSecAttrKeyType,
        kSecAttrKeyTypeECSECPrimeRandom, kSecAttrTokenID, kSecAttrTokenIDSecureEnclave,
        kSecPrivateKeyAttrs,
    };
    use security_framework_sys::key::{
        SecKeyCopyExternalRepresentation, SecKeyCopyPublicKey, SecKeyCreateRandomKey,
        SecKeyCreateSignature, kSecKeyAlgorithmECDSASignatureMessageX962SHA256,
    };
    use tauri::AppHandle;

    use super::Refusal;

    #[link(name = "LocalAuthentication", kind = "framework")]
    unsafe extern "C" {}

    /// The Simulator makes no key that takes a face, so there only the prompt does.
    const SIMULATOR: bool = cfg!(target_abi = "sim");
    const ACCESS: usize = if SIMULATOR {
        kSecAccessControlPrivateKeyUsage as usize
    } else {
        (kSecAccessControlPrivateKeyUsage | kSecAccessControlBiometryCurrentSet) as usize
    };
    const BIOMETRICS_POLICY: isize = 1;
    const OPERATION_SIGN: isize = 3;
    const REASON: &str = "unlock Ratspeak";
    /// The system takes its own prompt down long before this.
    const PROMPT_LASTS: Duration = Duration::from_secs(300);

    fn context() -> Retained<AnyObject> {
        // SAFETY: LAContext's plain initializer.
        unsafe { msg_send![class!(LAContext), new] }
    }

    pub fn kind() -> Option<&'static str> {
        let context = context();
        // SAFETY: both take and return plain integers; a null error is allowed.
        let (ready, kind): (Bool, isize) = unsafe {
            (
                msg_send![&*context, canEvaluatePolicy: BIOMETRICS_POLICY, error: std::ptr::null_mut::<*mut AnyObject>()],
                msg_send![&*context, biometryType],
            )
        };
        if !ready.as_bool() {
            return None;
        }
        match kind {
            1 => Some("touch_id"),
            2 => Some("face_id"),
            4 => Some("optic_id"),
            _ => None,
        }
    }

    fn access() -> Result<CFType, Refusal> {
        // SAFETY: a static protection class and flags; the result is owned.
        unsafe {
            let access = SecAccessControlCreateWithFlags(
                std::ptr::null(),
                kSecAttrAccessibleWhenUnlockedThisDeviceOnly.cast(),
                ACCESS,
                std::ptr::null_mut(),
            );
            if access.is_null() {
                return Err(Refusal::Unavailable);
            }
            Ok(CFType::wrap_under_create_rule(access.cast()))
        }
    }

    /// Says in the log why Security refused, for a report; takes `error`.
    fn refused(doing: &str, error: core_foundation::error::CFErrorRef) -> Refusal {
        if error.is_null() {
            tracing::warn!(reason = "biometry_key", doing, "no reason given");
        } else {
            // SAFETY: an owned error from a call that failed.
            let error = unsafe { CFError::wrap_under_create_rule(error) };
            tracing::warn!(
                reason = "biometry_key",
                doing,
                code = i64::try_from(error.code()).unwrap_or_default(),
                "{}",
                error.description()
            );
        }
        Refusal::Unavailable
    }

    fn constant(name: core_foundation::string::CFStringRef) -> CFString {
        // SAFETY: a framework constant.
        unsafe { CFString::wrap_under_get_rule(name) }
    }

    /// A key and what CoreFoundation owns of it.
    struct Key(CFType);

    impl Key {
        /// # Safety
        /// `key` is an owned reference, or null.
        unsafe fn owned(key: SecKeyRef) -> Option<Self> {
            (!key.is_null()).then(|| Self(unsafe { CFType::wrap_under_create_rule(key.cast()) }))
        }

        fn raw(&self) -> SecKeyRef {
            self.0.as_CFTypeRef().cast_mut().cast()
        }

        /// The uncompressed point.
        fn public(&self) -> Option<Vec<u8>> {
            // SAFETY: a live key; both results are owned.
            unsafe {
                let public = Self::owned(SecKeyCopyPublicKey(self.raw()))?;
                let point = SecKeyCopyExternalRepresentation(public.raw(), std::ptr::null_mut());
                (!point.is_null()).then(|| CFData::wrap_under_create_rule(point).to_vec())
            }
        }
    }

    pub fn enroll(app: &AppHandle) -> Result<Vec<u8>, Refusal> {
        forget(app);
        let mut error = std::ptr::null_mut();
        // SAFETY: framework constants, and dictionaries that outlive the call.
        let key = unsafe {
            let mut private = vec![
                (
                    constant(kSecAttrIsPermanent),
                    CFBoolean::from(kept::PERMANENT).as_CFType(),
                ),
                (constant(kSecAttrAccessControl), access()?),
            ];
            private.extend(kept::name());
            let private = CFDictionary::from_CFType_pairs(&private);
            let attributes = CFDictionary::from_CFType_pairs(&[
                (
                    constant(kSecAttrKeyType),
                    constant(kSecAttrKeyTypeECSECPrimeRandom).as_CFType(),
                ),
                (
                    constant(kSecAttrKeySizeInBits),
                    CFNumber::from(256).as_CFType(),
                ),
                (
                    constant(kSecAttrTokenID),
                    constant(kSecAttrTokenIDSecureEnclave).as_CFType(),
                ),
                (constant(kSecPrivateKeyAttrs), private.as_CFType()),
            ]);
            Key::owned(SecKeyCreateRandomKey(
                attributes.as_concrete_TypeRef(),
                &mut error,
            ))
        }
        .ok_or_else(|| refused("make", error))?;
        kept::keep(app, &key).ok_or(Refusal::Unavailable)?;
        key.public().ok_or(Refusal::Unavailable)
    }

    pub fn key(app: &AppHandle) -> Option<Vec<u8>> {
        kept::load(app, &context())?.public()
    }

    pub fn forget(app: &AppHandle) {
        kept::forget(app);
    }

    pub fn sign(app: &AppHandle, proof: &[u8]) -> Result<(Vec<u8>, Vec<u8>), Refusal> {
        let context = context();
        ask(&context)?;
        let key = kept::load(app, &context).ok_or(Refusal::Changed)?;
        let public = key.public().ok_or(Refusal::Changed)?;
        let mut error = std::ptr::null_mut();
        // SAFETY: a live key and data that outlives the call; the result is owned.
        let signature = unsafe {
            let signature = SecKeyCreateSignature(
                key.raw(),
                kSecKeyAlgorithmECDSASignatureMessageX962SHA256,
                CFData::from_buffer(proof).as_concrete_TypeRef(),
                &mut error,
            );
            if signature.is_null() {
                refused("sign", error);
                // The prompt took this face or finger, and the key did not.
                return Err(Refusal::Changed);
            }
            CFData::wrap_under_create_rule(signature).to_vec()
        };
        Ok((public, signature))
    }

    /// The system's prompt; `context` then signs without another.
    fn ask(context: &Retained<AnyObject>) -> Result<(), Refusal> {
        let access = access()?;
        let (answer, answered) = mpsc::channel();
        let reply = RcBlock::new(move |ok: Bool, error: *mut AnyObject| {
            let code: isize = if error.is_null() {
                0
            } else {
                // SAFETY: an NSError for the length of the call.
                unsafe { msg_send![error, code] }
            };
            let _ = answer.send((ok.as_bool(), code));
        });
        // SAFETY: the context copies the block and the strings, and retains the
        // access control. No password button: the page has the passcode's.
        unsafe {
            let _: () = msg_send![&**context, setLocalizedFallbackTitle: &*NSString::from_str("")];
            let access: SecAccessControlRef = access.as_CFTypeRef().cast_mut().cast();
            if SIMULATOR {
                let _: () = msg_send![
                    &**context,
                    evaluatePolicy: BIOMETRICS_POLICY,
                    localizedReason: &*NSString::from_str(REASON),
                    reply: &*reply
                ];
            } else {
                let _: () = msg_send![
                    &**context,
                    evaluateAccessControl: access.cast::<AccessControl>(),
                    operation: OPERATION_SIGN,
                    localizedReason: &*NSString::from_str(REASON),
                    reply: &*reply
                ];
            }
        }
        match answered.recv_timeout(PROMPT_LASTS) {
            Ok((true, _)) => Ok(()),
            // LAError: userCancel, userFallback, systemCancel, appCancel,
            // notInteractive.
            Ok((false, -2 | -3 | -4 | -9 | -1004)) => Err(Refusal::Cancelled),
            answer => {
                tracing::warn!(reason = "biometry_prompt", ?answer, "no match");
                Err(Refusal::Unavailable)
            }
        }
    }

    #[repr(C)]
    struct AccessControl([u8; 0]);

    // SAFETY: how the Objective-C headers encode SecAccessControlRef.
    unsafe impl objc2::RefEncode for AccessControl {
        const ENCODING_REF: objc2::Encoding =
            objc2::Encoding::Pointer(&objc2::Encoding::Struct("__SecAccessControl", &[]));
    }

    /// iPhone: one key in the keychain both apps share, so turning it on in
    /// one is enough.
    #[cfg(target_os = "ios")]
    mod kept {
        use core_foundation::bundle::CFBundle;
        use security_framework_sys::base::errSecSuccess;
        use security_framework_sys::item::{
            kSecAttrAccessGroup, kSecClass, kSecClassKey, kSecReturnRef,
            kSecUseAuthenticationContext,
        };
        use security_framework_sys::keychain_item::{SecItemCopyMatching, SecItemDelete};

        use super::*;

        pub const PERMANENT: bool = true;
        const TAG: &[u8] = b"org.ratspeak.applock.v1";

        #[link(name = "Security", kind = "framework")]
        unsafe extern "C" {
            static kSecAttrApplicationTag: core_foundation::string::CFStringRef;
        }

        pub fn name() -> Vec<(CFString, CFType)> {
            // SAFETY: a framework constant.
            let (tag, group) = unsafe {
                (
                    constant(kSecAttrApplicationTag),
                    constant(kSecAttrAccessGroup),
                )
            };
            let mut name = vec![(tag, CFData::from_buffer(TAG).as_CFType())];
            // The App Group's identifier is a keychain access group too.
            if let Some(shared) = CFBundle::main_bundle()
                .info_dictionary()
                .find(CFString::from_static_string(crate::ios_group::INFO_KEY))
            {
                name.push((group, (*shared).clone()));
            }
            name
        }

        fn query() -> Vec<(CFString, CFType)> {
            let mut query = name();
            // SAFETY: framework constants.
            unsafe {
                query.push((constant(kSecClass), constant(kSecClassKey).as_CFType()));
                query.push((
                    constant(kSecAttrTokenID),
                    constant(kSecAttrTokenIDSecureEnclave).as_CFType(),
                ));
            }
            query
        }

        /// Kept as it was made; found again, or the lock would never offer it.
        pub fn keep(app: &AppHandle, _: &Key) -> Option<()> {
            let found = load(app, &context()).is_some();
            if !found {
                tracing::warn!(reason = "biometry_key", "the key made is not found");
            }
            found.then_some(())
        }

        pub fn load(_: &AppHandle, context: &Retained<AnyObject>) -> Option<Key> {
            let mut query = query();
            let mut found = std::ptr::null();
            // SAFETY: the context is an object like any CFType; what is found is owned.
            unsafe {
                query.push((constant(kSecReturnRef), CFBoolean::true_value().as_CFType()));
                query.push((
                    constant(kSecUseAuthenticationContext),
                    CFType::wrap_under_get_rule(Retained::as_ptr(context).cast()),
                ));
                let query = CFDictionary::from_CFType_pairs(&query);
                let status = SecItemCopyMatching(query.as_concrete_TypeRef(), &mut found);
                (status == errSecSuccess).then(|| Key::owned(found.cast_mut().cast()))?
            }
        }

        pub fn forget(_: &AppHandle) {
            let query = CFDictionary::from_CFType_pairs(&query());
            // SAFETY: a query that outlives the call.
            unsafe { SecItemDelete(query.as_concrete_TypeRef()) };
        }
    }

    /// Mac: a keychain for such keys needs a provisioning profile, so the
    /// Secure Enclave's own sealed copy, useless anywhere else, is a file.
    #[cfg(target_os = "macos")]
    mod kept {
        use std::path::PathBuf;

        use security_framework_sys::item::{kSecAttrKeyClass, kSecAttrKeyClassPrivate};
        use security_framework_sys::key::{SecKeyCopyAttributes, SecKeyCreateWithData};
        use tauri::Manager;

        use super::*;

        pub const PERMANENT: bool = false;
        /// `kSecAttrTokenOID`, what CryptoKit's `dataRepresentation` holds.
        const SEALED: &str = "toid";

        pub fn name() -> Vec<(CFString, CFType)> {
            Vec::new()
        }

        fn file(app: &AppHandle) -> Option<PathBuf> {
            Some(app.path().app_config_dir().ok()?.join("app-lock.key"))
        }

        pub fn keep(app: &AppHandle, key: &Key) -> Option<()> {
            // SAFETY: a live key; the dictionary is owned.
            let attributes: CFDictionary<CFString, CFType> = unsafe {
                let attributes = SecKeyCopyAttributes(key.raw());
                if attributes.is_null() {
                    return None;
                }
                CFDictionary::wrap_under_create_rule(attributes)
            };
            let sealed = attributes
                .find(CFString::from_static_string(SEALED))?
                .downcast::<CFData>()?;
            let file = file(app)?;
            std::fs::create_dir_all(file.parent()?).ok()?;
            std::fs::write(file, sealed.bytes()).ok()
        }

        pub fn load(app: &AppHandle, context: &Retained<AnyObject>) -> Option<Key> {
            let sealed = std::fs::read(file(app)?).ok()?;
            // SAFETY: framework constants; the context is an object like any
            // CFType; the key is owned.
            unsafe {
                let attributes = CFDictionary::from_CFType_pairs(&[
                    (
                        constant(kSecAttrKeyType),
                        constant(kSecAttrKeyTypeECSECPrimeRandom).as_CFType(),
                    ),
                    (
                        constant(kSecAttrKeyClass),
                        constant(kSecAttrKeyClassPrivate).as_CFType(),
                    ),
                    (
                        constant(kSecAttrTokenID),
                        constant(kSecAttrTokenIDSecureEnclave).as_CFType(),
                    ),
                    (
                        CFString::from_static_string(SEALED),
                        CFData::from_buffer(&sealed).as_CFType(),
                    ),
                    (
                        // `kSecUseAuthenticationContext`.
                        CFString::from_static_string("u_AuthCtx"),
                        CFType::wrap_under_get_rule(Retained::as_ptr(context).cast()),
                    ),
                ]);
                Key::owned(SecKeyCreateWithData(
                    CFData::from_buffer(&[]).as_concrete_TypeRef(),
                    attributes.as_concrete_TypeRef(),
                    std::ptr::null_mut(),
                ))
            }
        }

        pub fn forget(app: &AppHandle) {
            if let Some(file) = file(app) {
                let _ = std::fs::remove_file(file);
            }
        }
    }
}

#[cfg(target_os = "android")]
mod platform {
    use tauri::AppHandle;

    use super::Refusal;
    use crate::android_host::biometry as call;

    pub fn kind() -> Option<&'static str> {
        match call("kind", None).as_deref() {
            Some("fingerprint") => Some("fingerprint"),
            Some("face") => Some("face_unlock"),
            _ => None,
        }
    }

    pub fn key(_: &AppHandle) -> Option<Vec<u8>> {
        hex::decode(call("key", None)?).ok()
    }

    pub fn enroll(_: &AppHandle) -> Result<Vec<u8>, Refusal> {
        call("enroll", None)
            .and_then(|key| hex::decode(key).ok())
            .ok_or(Refusal::Unavailable)
    }

    /// `key:signature` in hex, or why not.
    pub fn sign(_: &AppHandle, proof: &[u8]) -> Result<(Vec<u8>, Vec<u8>), Refusal> {
        let answer = call("sign", Some(proof)).ok_or(Refusal::Unavailable)?;
        match answer.as_str() {
            "cancelled" => Err(Refusal::Cancelled),
            "changed" => Err(Refusal::Changed),
            signed => signed
                .split_once(':')
                .and_then(|(key, signature)| {
                    Some((hex::decode(key).ok()?, hex::decode(signature).ok()?))
                })
                .ok_or(Refusal::Unavailable),
        }
    }

    pub fn forget(_: &AppHandle) {
        call("forget", None);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
mod platform {
    use tauri::AppHandle;

    use super::Refusal;

    pub fn kind() -> Option<&'static str> {
        None
    }

    pub fn key(_: &AppHandle) -> Option<Vec<u8>> {
        None
    }

    pub fn enroll(_: &AppHandle) -> Result<Vec<u8>, Refusal> {
        Err(Refusal::Unavailable)
    }

    pub fn sign(_: &AppHandle, _: &[u8]) -> Result<(Vec<u8>, Vec<u8>), Refusal> {
        Err(Refusal::Unavailable)
    }

    pub fn forget(_: &AppHandle) {}
}

/// iOS pictures an app for the switcher as it leaves the screen.
#[cfg(target_os = "ios")]
mod cover {
    use std::cell::RefCell;
    use std::sync::Once;
    use std::sync::atomic::{AtomicBool, Ordering};

    use block2::RcBlock;
    use objc2::encode::{Encode, Encoding};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;

    static ON: AtomicBool = AtomicBool::new(false);
    static WATCH: Once = Once::new();

    thread_local! {
        static COVERS: RefCell<Vec<Retained<AnyObject>>> = const { RefCell::new(Vec::new()) };
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Rect([f64; 4]);

    // SAFETY: CGRect is two pairs of CGFloat.
    unsafe impl Encode for Rect {
        const ENCODING: Encoding = Encoding::Struct(
            "CGRect",
            &[
                Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]),
                Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]),
            ],
        );
    }

    /// On the main thread.
    pub fn set(on: bool) {
        ON.store(on, Ordering::Relaxed);
        WATCH.call_once(|| {
            watch("UIApplicationDidEnterBackgroundNotification", || {
                if ON.load(Ordering::Relaxed) {
                    raise();
                }
            });
            watch("UIApplicationWillEnterForegroundNotification", lower);
        });
    }

    fn watch(name: &str, act: fn()) {
        let block = RcBlock::new(move |_: *mut AnyObject| act());
        // SAFETY: posted on the main thread; the center keeps the block and
        // the observer for the process's life.
        unsafe {
            let center: Retained<AnyObject> =
                msg_send![class!(NSNotificationCenter), defaultCenter];
            let _: Retained<AnyObject> = msg_send![
                &*center,
                addObserverForName: &*NSString::from_str(name),
                object: std::ptr::null::<AnyObject>(),
                queue: std::ptr::null::<AnyObject>(),
                usingBlock: &*block
            ];
        }
    }

    fn raise() {
        // SAFETY: UIKit on the main thread; every window outlives the call.
        unsafe {
            let app: Retained<AnyObject> = msg_send![class!(UIApplication), sharedApplication];
            let windows: Retained<AnyObject> = msg_send![&*app, windows];
            let count: usize = msg_send![&*windows, count];
            for index in 0..count {
                let window: Retained<AnyObject> = msg_send![&*windows, objectAtIndex: index];
                let bounds: Rect = msg_send![&*window, bounds];
                let allocated: *mut AnyObject = msg_send![class!(UIView), alloc];
                let view: *mut AnyObject = msg_send![allocated, initWithFrame: bounds];
                let Some(view) = Retained::from_raw(view) else {
                    continue;
                };
                let color = match page_color(&window) {
                    Some(color) => color,
                    None => msg_send![class!(UIColor), systemBackgroundColor],
                };
                let _: () = msg_send![&*view, setBackgroundColor: &*color];
                let _: () = msg_send![&*window, addSubview: &*view];
                COVERS.with_borrow_mut(|covers| covers.push(view));
            }
        }
    }

    /// The color the page in `view` gives itself.
    ///
    /// # Safety
    ///
    /// `view` is a UIView, on the main thread.
    unsafe fn page_color(view: &AnyObject) -> Option<Retained<AnyObject>> {
        // SAFETY: by the contract; the web view's class answers `themeColor`.
        unsafe {
            let web: bool = msg_send![view, isKindOfClass: AnyClass::get(c"WKWebView")?];
            if web {
                return msg_send![view, themeColor];
            }
            let children: Retained<AnyObject> = msg_send![view, subviews];
            let count: usize = msg_send![&*children, count];
            (0..count).find_map(|index| {
                let child: Retained<AnyObject> = msg_send![&*children, objectAtIndex: index];
                page_color(&child)
            })
        }
    }

    fn lower() {
        for view in COVERS.take() {
            // SAFETY: UIKit on the main thread.
            unsafe {
                let _: () = msg_send![&*view, removeFromSuperview];
            }
        }
    }
}
