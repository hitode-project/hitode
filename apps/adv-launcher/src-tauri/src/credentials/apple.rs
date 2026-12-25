//! The Keychain holds one device-local key, not a size-limited item per
//! provider. A file replacement commits its settings and secrets together.
use core_foundation::{
    base::{CFType, TCFType},
    boolean::CFBoolean,
    data::CFData,
    dictionary::CFDictionary,
    string::{CFString, CFStringRef},
};
use security_framework_sys::{
    base::{errSecDuplicateItem, errSecItemNotFound},
    item::{
        kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword, kSecReturnData,
        kSecValueData,
    },
    keychain_item::{SecItemAdd, SecItemCopyMatching},
};
use zeroize::Zeroizing;

#[cfg(target_os = "ios")]
unsafe extern "C" {
    static kSecAttrAccessible: CFStringRef;
    static kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly: CFStringRef;
}

pub(super) fn key(create: bool) -> Option<Zeroizing<[u8; 32]>> {
    // SAFETY: Security exports immutable CFString constants. The dictionaries
    // retain the owned values for each synchronous Security call.
    let field = |s: CFStringRef| unsafe { CFString::wrap_under_get_rule(s) };
    let mut attrs = unsafe {
        vec![
            (
                field(kSecClass),
                field(kSecClassGenericPassword).as_CFType(),
            ),
            (
                field(kSecAttrService),
                CFString::new("org.hitode.launcher.credentials").as_CFType(),
            ),
            (field(kSecAttrAccount), CFString::new("Hitode").as_CFType()),
        ]
    };
    let mut key = Zeroizing::new([0; 32]);
    let mut result = std::ptr::null();
    attrs.push((
        field(unsafe { kSecReturnData }),
        CFBoolean::true_value().as_CFType(),
    ));
    let query = CFDictionary::from_CFType_pairs(&attrs);
    // SAFETY: kSecReturnData asks for one retained CFData on success.
    let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
    if status == 0 && !result.is_null() {
        let data = unsafe { CFType::wrap_under_create_rule(result) }.downcast::<CFData>()?;
        key.copy_from_slice(<&[u8; 32]>::try_from(data.bytes()).ok()?);
        return Some(key);
    }
    if status != errSecItemNotFound || !create {
        return None;
    }
    attrs.pop();
    getrandom::fill(&mut *key).ok()?;
    #[cfg(target_os = "ios")]
    attrs.push((
        field(unsafe { kSecAttrAccessible }),
        field(unsafe { kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly }).as_CFType(),
    ));
    attrs.push((
        field(unsafe { kSecValueData }),
        CFData::from_buffer(&*key).as_CFType(),
    ));
    let add = CFDictionary::from_CFType_pairs(&attrs);
    // Add only: another process may already have encrypted data with its key.
    match unsafe { SecItemAdd(add.as_concrete_TypeRef(), std::ptr::null_mut()) } {
        0 => Some(key),
        code if code == errSecDuplicateItem => self::key(false),
        _ => None,
    }
}
