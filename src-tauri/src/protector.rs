//! Platform key protection for the database key.

use keel_core::keystore::DeviceProtector;

/// (device protector, biometric protector if the device supports strong biometrics)
pub type Protectors = (Box<dyn DeviceProtector>, Option<Box<dyn DeviceProtector>>);

#[cfg(target_os = "android")]
pub fn platform<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Protectors {
    use tauri::Manager;
    match app.try_state::<android::NativeHandle<R>>() {
        Some(h) => {
            let bio: Option<Box<dyn DeviceProtector>> = if android::biometric_available(&h.0) {
                Some(Box::new(android::Biometric(h.0.clone())))
            } else {
                None
            };
            (Box::new(android::AndroidKeystore(h.0.clone())), bio)
        }
        None => (Box::new(keel_core::keystore::PlainProtector), None),
    }
}

/// Windows: the database key is protected with DPAPI, bound to the signed-in Windows user.
#[cfg(windows)]
pub fn platform<R: tauri::Runtime>(_app: &tauri::AppHandle<R>) -> Protectors {
    (Box::new(windows::Dpapi), None)
}

/// macOS and Linux: a wrapping key kept in the Keychain / Secret Service. If no secret store is
/// available (e.g. a minimal Linux desktop), the key file stays unprotected and Settings says so.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn platform<R: tauri::Runtime>(_app: &tauri::AppHandle<R>) -> Protectors {
    match os_keyring::OsKeyring::open() {
        Some(k) => (Box::new(k), None),
        None => (Box::new(keel_core::keystore::PlainProtector), None),
    }
}

/// Any other desktop (development only): no OS protector.
#[cfg(not(any(
    target_os = "android",
    windows,
    target_os = "macos",
    target_os = "linux"
)))]
pub fn platform<R: tauri::Runtime>(_app: &tauri::AppHandle<R>) -> Protectors {
    (Box::new(keel_core::keystore::PlainProtector), None)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod os_keyring {
    use keel_core::crypto;
    use keel_core::keystore::DeviceProtector;
    use zeroize::Zeroizing;

    const SERVICE: &str = "com.keel.finance";
    const ACCOUNT: &str = "database-key-wrap-v1";
    const AAD: &[u8] = b"keel-os-keyring-v1";

    pub struct OsKeyring {
        key: Zeroizing<[u8; 32]>,
    }

    impl OsKeyring {
        /// Read the wrapping key from the OS secret store, creating it on first use.
        pub fn open() -> Option<Self> {
            let entry = keyring::Entry::new(SERVICE, ACCOUNT).ok()?;
            match entry.get_secret() {
                Ok(v) if v.len() == 32 => {
                    let mut key = Zeroizing::new([0u8; 32]);
                    key.copy_from_slice(&v);
                    Some(Self { key })
                }
                Ok(_) => None,
                Err(keyring::Error::NoEntry) => {
                    let key: Zeroizing<[u8; 32]> = Zeroizing::new(crypto::random().ok()?);
                    entry.set_secret(key.as_slice()).ok()?;
                    // Read back to be sure the store really keeps it.
                    let back = entry.get_secret().ok()?;
                    (back.as_slice() == key.as_slice()).then_some(Self { key })
                }
                Err(_) => None,
            }
        }
    }

    impl DeviceProtector for OsKeyring {
        fn scheme(&self) -> &'static str {
            if cfg!(target_os = "macos") {
                "macos-keychain"
            } else {
                "linux-secret-service"
            }
        }
        fn protect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            crypto::seal(&self.key, data, AAD).map_err(|_| "wrap failed".to_owned())
        }
        fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            crypto::open(&self.key, data, AAD)
                .map(|v| v.to_vec())
                .ok_or_else(|| "unwrap failed".to_owned())
        }
    }
}

#[cfg(windows)]
pub mod windows {
    use keel_core::keystore::DeviceProtector;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    /// Fixed extra entropy so other programs using DPAPI for the same user cannot unwrap
    /// Keel's key by accident.
    const ENTROPY: &[u8] = b"keel-dek-wrap-v1";

    pub struct Dpapi;

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        }
    }

    fn run(data: &[u8], protect: bool) -> Result<Vec<u8>, String> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: input/entropy point to live slices for the duration of the call; on success
        // DPAPI allocates `out` with LocalAlloc, which is copied and then freed with LocalFree.
        let ok = unsafe {
            if protect {
                CryptProtectData(
                    &input,
                    std::ptr::null(),
                    &entropy,
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    std::ptr::null_mut(),
                    &entropy,
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            }
        };
        if ok == 0 || out.pbData.is_null() {
            return Err(if protect {
                "dpapi protect failed"
            } else {
                "dpapi unprotect failed"
            }
            .into());
        }
        // SAFETY: DPAPI returned `cbData` valid bytes at `pbData`.
        let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
        unsafe {
            std::ptr::write_bytes(out.pbData, 0, out.cbData as usize);
            LocalFree(out.pbData as _);
        }
        Ok(bytes)
    }

    impl DeviceProtector for Dpapi {
        fn scheme(&self) -> &'static str {
            "windows-dpapi"
        }
        fn protect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            run(data, true)
        }
        fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            run(data, false)
        }
    }
}

#[cfg(target_os = "android")]
pub mod android {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use keel_core::keystore::DeviceProtector;
    use serde::{Deserialize, Serialize};
    use tauri::plugin::{Builder, PluginHandle, TauriPlugin};
    use tauri::{Manager, Runtime};
    use zeroize::Zeroizing;

    pub struct NativeHandle<R: Runtime>(pub PluginHandle<R>);

    /// Registers the Kotlin `KeelPlugin` (gen/android/.../KeelPlugin.kt).
    pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
        Builder::new("keel-native")
            .setup(|app, api| {
                let handle = api.register_android_plugin("com.keel.finance", "KeelPlugin")?;
                app.manage(NativeHandle(handle));
                Ok(())
            })
            .build()
    }

    #[derive(Serialize)]
    struct DataArgs<'a> {
        data: &'a str,
    }

    #[derive(Serialize)]
    struct PromptArgs<'a> {
        data: &'a str,
        title: &'a str,
        cancel: &'a str,
    }

    #[derive(Deserialize)]
    struct DataResp {
        data: String,
    }

    #[derive(Deserialize)]
    struct BioStatus {
        available: bool,
    }

    pub fn biometric_available<R: Runtime>(h: &PluginHandle<R>) -> bool {
        h.run_mobile_plugin::<BioStatus>("bioStatus", ())
            .map(|s| s.available)
            .unwrap_or(false)
    }

    fn call<R: Runtime, A: Serialize>(
        h: &PluginHandle<R>,
        method: &str,
        args: A,
    ) -> Result<Vec<u8>, String> {
        let resp: DataResp = h
            .run_mobile_plugin(method, args)
            .map_err(|_| format!("{method} failed"))?;
        let resp = Zeroizing::new(resp.data);
        STANDARD
            .decode(resp.as_bytes())
            .map_err(|_| "invalid native response".into())
    }

    /// Wraps the database key with a non-exportable AES-256-GCM key in the Android Keystore.
    pub struct AndroidKeystore<R: Runtime>(pub PluginHandle<R>);

    impl<R: Runtime> DeviceProtector for AndroidKeystore<R> {
        fn scheme(&self) -> &'static str {
            "android-keystore"
        }
        fn protect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            let e = Zeroizing::new(STANDARD.encode(data));
            call(&self.0, "wrap", DataArgs { data: &e })
        }
        fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            let e = STANDARD.encode(data);
            call(&self.0, "unwrap", DataArgs { data: &e })
        }
    }

    /// Keystore key usable only after a strong biometric check (the system prompt is shown).
    pub struct Biometric<R: Runtime>(pub PluginHandle<R>);

    impl<R: Runtime> DeviceProtector for Biometric<R> {
        fn scheme(&self) -> &'static str {
            "android-biometric"
        }
        fn protect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            let e = Zeroizing::new(STANDARD.encode(data));
            call(
                &self.0,
                "bioWrap",
                PromptArgs {
                    data: &e,
                    title: "Confirm to turn on biometric unlock",
                    cancel: "Cancel",
                },
            )
        }
        fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            let e = STANDARD.encode(data);
            call(
                &self.0,
                "bioUnwrap",
                PromptArgs {
                    data: &e,
                    title: "Unlock Keel",
                    cancel: "Use PIN",
                },
            )
        }
    }
}
