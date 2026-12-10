//! Android TLS setup for the Pubky client.
//!
//! pubky 0.16 verifies TLS with `rustls-platform-verifier`, which on Android
//! reads the system trust store through the JVM and fails until it is given an
//! application context. Each native library holds its own copy, so bitkit-core
//! needs this call even when another library already ran its own.

/// Called from Kotlin as `to.bitkit.services.RustlsInit.nativeInit(context)`.
///
/// Run it once before the first Pubky call; repeated calls are harmless.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_to_bitkit_services_RustlsInit_nativeInit<'caller>(
    mut env: jni22::EnvUnowned<'caller>,
    _class: jni22::objects::JClass<'caller>,
    context: jni22::objects::JObject<'caller>,
) -> jni22::sys::jboolean {
    let outcome = env
        .with_env(|env| rustls_platform_verifier::android::init_with_env(env, context))
        .into_outcome();
    match outcome {
        jni22::Outcome::Ok(()) => true.into(),
        jni22::Outcome::Err(err) => {
            log::error!("failed to initialize the Android rustls platform verifier: {err:?}");
            false.into()
        }
        jni22::Outcome::Panic(_) => {
            log::error!("panic while initializing the Android rustls platform verifier");
            false.into()
        }
    }
}
