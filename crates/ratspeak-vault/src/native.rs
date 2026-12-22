//! The device's own keystore: the login keychain, Credential Manager, or
//! Secret Service on computers, the keychain Ratspeak Core, its tunnel, and
//! Ratspeak share on iPhone, and a hardware-backed key on Android. It can be
//! read while the device is locked, once it has been unlocked after a restart:
//! messages arrive then too.

use zeroize::Zeroizing;

use crate::profile_key::{Keystore, KeystoreError, SyncedSecrets};

/// Android: the process's JavaVM, from the library's `JNI_OnLoad`.
#[cfg(target_os = "android")]
pub fn set_java_vm(vm: jni::JavaVM) {
    let _ = platform::JAVA_VM.set(vm);
}

pub struct NativeKeystore;

impl Keystore for NativeKeystore {
    fn name(&self) -> &'static str {
        "device"
    }

    fn read(&self, profile: &str) -> Result<Zeroizing<Vec<u8>>, KeystoreError> {
        platform::read(profile).map(Zeroizing::new)
    }

    fn write(&self, profile: &str, secret: &[u8]) -> Result<(), KeystoreError> {
        platform::write(profile, secret)
    }

    fn delete(&self, profile: &str) -> Result<(), KeystoreError> {
        match platform::delete(profile) {
            Err(KeystoreError::Missing) => Ok(()),
            done => done,
        }
    }

    fn synced(&self) -> Option<&dyn SyncedSecrets> {
        #[cfg(target_os = "ios")]
        return Some(&platform::ICloudKeychain);
        #[cfg(not(target_os = "ios"))]
        None
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
mod platform {
    use super::KeystoreError;

    fn entry(profile: &str) -> Result<keyring::Entry, KeystoreError> {
        keyring::Entry::new("org.ratspeak.profile.v1", profile).map_err(error)
    }

    fn error(error: keyring::Error) -> KeystoreError {
        match error {
            keyring::Error::NoEntry => KeystoreError::Missing,
            other => KeystoreError::Unavailable(other.to_string()),
        }
    }

    pub fn read(profile: &str) -> Result<Vec<u8>, KeystoreError> {
        entry(profile)?.get_secret().map_err(error)
    }

    pub fn write(profile: &str, secret: &[u8]) -> Result<(), KeystoreError> {
        entry(profile)?.set_secret(secret).map_err(error)
    }

    pub fn delete(profile: &str) -> Result<(), KeystoreError> {
        entry(profile)?.delete_credential().map_err(error)
    }
}

#[cfg(target_os = "ios")]
mod platform {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::bundle::CFBundle;
    use core_foundation::data::CFData;
    use core_foundation::dictionary::CFMutableDictionary;
    use core_foundation::string::{CFString, CFStringRef};
    use core_foundation_sys::base::{CFTypeRef, OSStatus};
    use security_framework_sys::access_control::kSecAttrAccessibleAfterFirstUnlock;
    use security_framework_sys::base::{errSecItemNotFound, errSecSuccess};
    use security_framework_sys::item::{
        kSecAttrAccessGroup, kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword,
        kSecReturnData, kSecValueData,
    };
    use security_framework_sys::keychain_item::{SecItemAdd, SecItemCopyMatching, SecItemDelete};

    use zeroize::Zeroizing;

    use super::{KeystoreError, SyncedSecrets};

    unsafe extern "C" {
        static kSecAttrAccessible: CFStringRef;
        static kSecAttrSynchronizable: CFStringRef;
    }

    type Query = CFMutableDictionary<CFString, CFType>;

    fn name(name: CFStringRef) -> CFString {
        // SAFETY: a constant of the Security framework.
        unsafe { CFString::wrap_under_get_rule(name) }
    }

    /// The keychain group `key` names in the Info.plist of every Ratspeak process.
    fn group(key: &'static str) -> Result<CFString, KeystoreError> {
        CFBundle::main_bundle()
            .info_dictionary()
            .find(CFString::from_static_string(key))
            .and_then(|group| group.downcast::<CFString>())
            .ok_or_else(|| KeystoreError::Unavailable(format!("the app names no {key}")))
    }

    fn items(service: &str, group: CFString) -> Query {
        let mut query = Query::new();
        // SAFETY: constants of the Security framework.
        unsafe {
            query.add(
                &name(kSecClass),
                &name(kSecClassGenericPassword).as_CFType(),
            );
            query.add(&name(kSecAttrService), &CFString::new(service).as_CFType());
            query.add(&name(kSecAttrAccessGroup), &group.as_CFType());
        }
        query
    }

    /// The App Group's identifier is a keychain access group too.
    fn query(profile: &str) -> Result<Query, KeystoreError> {
        let mut query = items("org.ratspeak.profile.v1", group("RatspeakAppGroup")?);
        // SAFETY: as in `items`.
        unsafe {
            query.add(&name(kSecAttrAccount), &CFString::new(profile).as_CFType());
        }
        Ok(query)
    }

    /// `profile`'s items in iCloud Keychain, or the one of a `way` in. Apple
    /// syncs only what a keychain group holds, never an App Group's.
    fn synced(profile: &str, way: Option<&str>) -> Result<Query, KeystoreError> {
        let service = format!("org.ratspeak.profile.v1.{profile}");
        let mut query = items(&service, group("RatspeakKeychainGroup")?);
        // SAFETY: as in `items`.
        unsafe {
            query.add(
                &name(kSecAttrSynchronizable),
                &CFBoolean::true_value().as_CFType(),
            );
            if let Some(way) = way {
                query.add(&name(kSecAttrAccount), &CFString::new(way).as_CFType());
            }
        }
        Ok(query)
    }

    pub struct ICloudKeychain;

    impl SyncedSecrets for ICloudKeychain {
        fn read(&self, profile: &str, way: &str) -> Result<Zeroizing<Vec<u8>>, KeystoreError> {
            find(synced(profile, Some(way))?).map(Zeroizing::new)
        }

        fn write(&self, profile: &str, way: &str, secret: &[u8]) -> Result<(), KeystoreError> {
            replace(synced(profile, Some(way))?, secret)
        }

        fn delete(&self, profile: &str, way: Option<&str>) -> Result<(), KeystoreError> {
            remove(&synced(profile, way)?)
        }
    }

    fn checked(status: OSStatus) -> Result<(), KeystoreError> {
        match status {
            status if status == errSecSuccess => Ok(()),
            status if status == errSecItemNotFound => Err(KeystoreError::Missing),
            status => Err(KeystoreError::Unavailable(format!(
                "keychain error {status}"
            ))),
        }
    }

    pub fn read(profile: &str) -> Result<Vec<u8>, KeystoreError> {
        find(query(profile)?)
    }

    pub fn write(profile: &str, secret: &[u8]) -> Result<(), KeystoreError> {
        replace(query(profile)?, secret)
    }

    pub fn delete(profile: &str) -> Result<(), KeystoreError> {
        remove(&query(profile)?)
    }

    fn find(mut query: Query) -> Result<Vec<u8>, KeystoreError> {
        let mut found: CFTypeRef = std::ptr::null();
        // SAFETY: a well-formed query, and data the call hands over to us.
        unsafe {
            query.add(&name(kSecReturnData), &CFBoolean::true_value().as_CFType());
            checked(SecItemCopyMatching(query.as_concrete_TypeRef(), &mut found))?;
            if found.is_null() {
                return Err(KeystoreError::Missing);
            }
            Ok(CFData::wrap_under_create_rule(found.cast_mut().cast())
                .bytes()
                .to_vec())
        }
    }

    fn replace(mut item: Query, secret: &[u8]) -> Result<(), KeystoreError> {
        match remove(&item) {
            Ok(()) | Err(KeystoreError::Missing) => {}
            Err(error) => return Err(error),
        }
        // SAFETY: as in `query`.
        unsafe {
            item.add(
                &name(kSecAttrAccessible),
                &name(kSecAttrAccessibleAfterFirstUnlock).as_CFType(),
            );
            item.add(
                &name(kSecValueData),
                &CFData::from_buffer(secret).as_CFType(),
            );
            checked(SecItemAdd(item.as_concrete_TypeRef(), std::ptr::null_mut()))
        }
    }

    fn remove(query: &Query) -> Result<(), KeystoreError> {
        // SAFETY: a well-formed query.
        checked(unsafe { SecItemDelete(query.as_concrete_TypeRef()) })
    }
}

#[cfg(target_os = "android")]
mod platform {
    use std::sync::OnceLock;

    use jni::objects::{JClass, JObject, JValue};

    use super::KeystoreError;

    pub static JAVA_VM: OnceLock<jni::JavaVM> = OnceLock::new();

    fn with_store<T>(
        run: impl FnOnce(&jni::JNIEnv, JClass, JObject) -> jni::errors::Result<T>,
    ) -> Result<T, KeystoreError> {
        let unavailable = |why: &str| KeystoreError::Unavailable(why.into());
        let vm = JAVA_VM.get().ok_or_else(|| unavailable("no Java VM yet"))?;
        let env = vm
            .attach_current_thread()
            .map_err(|_| unavailable("the thread did not attach"))?;
        let result = (|| {
            let app = env
                .call_static_method(
                    env.find_class("android/app/ActivityThread")?,
                    "currentApplication",
                    "()Landroid/app/Application;",
                    &[],
                )?
                .l()?;
            let loader = env
                .call_method(app, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
                .l()?;
            let name = env.new_string("org.ratspeak.core.client.RatspeakProfileSecrets")?;
            let class = env
                .call_method(
                    loader,
                    "loadClass",
                    "(Ljava/lang/String;)Ljava/lang/Class;",
                    &[JValue::Object(name.into())],
                )?
                .l()?;
            run(&env, JClass::from(class), app)
        })();
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        result.map_err(|_| unavailable("Android Keystore did not answer"))
    }

    pub fn read(profile: &str) -> Result<Vec<u8>, KeystoreError> {
        with_store(|env, class, app| {
            let id = env.new_string(profile)?;
            let array = env
                .call_static_method(
                    class,
                    "read",
                    "(Landroid/content/Context;Ljava/lang/String;)[B",
                    &[JValue::Object(app), JValue::Object(id.into())],
                )?
                .l()?;
            if array.is_null() {
                return Ok(None);
            }
            let array = array.into_inner();
            let secret = env.convert_byte_array(array)?;
            let len = env.get_array_length(array)?;
            env.set_byte_array_region(array, 0, &vec![0; len as usize])?;
            Ok(Some(secret))
        })?
        .ok_or(KeystoreError::Missing)
    }

    pub fn write(profile: &str, secret: &[u8]) -> Result<(), KeystoreError> {
        with_store(|env, class, app| {
            let id = env.new_string(profile)?;
            let secret = env.byte_array_from_slice(secret)?;
            env.call_static_method(
                class,
                "write",
                "(Landroid/content/Context;Ljava/lang/String;[B)V",
                &[
                    JValue::Object(app),
                    JValue::Object(id.into()),
                    JValue::Object(JObject::from(secret)),
                ],
            )?;
            Ok(())
        })
    }

    pub fn delete(profile: &str) -> Result<(), KeystoreError> {
        with_store(|env, class, app| {
            let id = env.new_string(profile)?;
            env.call_static_method(
                class,
                "delete",
                "(Landroid/content/Context;Ljava/lang/String;)V",
                &[JValue::Object(app), JValue::Object(id.into())],
            )?;
            Ok(())
        })
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "windows",
    target_os = "linux",
    target_os = "android"
)))]
mod platform {
    use super::KeystoreError;

    fn none<T>() -> Result<T, KeystoreError> {
        Err(KeystoreError::Unavailable("this system has none".into()))
    }

    pub fn read(_: &str) -> Result<Vec<u8>, KeystoreError> {
        none()
    }

    pub fn write(_: &str, _: &[u8]) -> Result<(), KeystoreError> {
        none()
    }

    pub fn delete(_: &str) -> Result<(), KeystoreError> {
        none()
    }
}
