# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Rust FFI library (`bitkitcore`) providing Bitcoin & Lightning functionality with UniFFI-generated bindings for iOS (Swift), Android (Kotlin), and Python.

## Build

```bash
cargo build                                    # Rust library
./build.sh <ios|android|python|all>            # Platform bindings
./build.sh -r --patch <target>                 # Bump version + build (--minor, --major)
```

Android bindings are built and published by `.github/workflows/gradle-publish.yml`.

## Test

```bash
cargo test                                     # All tests
cargo test modules::<module>                   # Single module (scanner, lnurl, onchain, onchain_wallet, activity, blocktank, trezor, jade, hardware_wallet, ur, pubky, paykit_route, pubky_swaps, usdt)
```

## Lint & Format

```bash
cargo clippy                                   # Lint
cargo fmt                                      # Format Rust
```

Android bindings use ktlint via Gradle plugin (`org.jlleitschuh.gradle.ktlint`), excluding generated code.

## Architecture

- `src/lib.rs` — UniFFI exports and module re-exports
- `src/modules/`: core modules: scanner, lnurl, onchain, onchain_wallet, activity, blocktank, trezor, jade, hardware_wallet, ur, pubky, paykit_route, pubky_swaps, usdt
- `bindings/` — Platform-specific binding outputs (ios/, android/, python/)
- `build.sh`, `build_ios.sh`, `build_android.sh`, `build_python.sh` — Build scripts

## Key Constraints

- **Version sync**: Version must match across `Cargo.toml`, `Package.swift`, and `bindings/android/gradle.properties`. Use `build.sh -r` to bump all three.
- **UniFFI**: Public types exposed to bindings are declared in `src/lib.rs`. Follow existing UniFFI patterns when adding new types.
- **Platform-specific deps**: Trezor uses Bluetooth-only on iOS, USB+Bluetooth on other platforms (see `Cargo.toml` target-specific dependencies). Jade's serial transport is desktop-only; `serialport` must keep `default-features = false` or CI loses `libudev`.
- **No cfg-gated UniFFI exports**: bindings are generated from the host library, so a host-only `#[uniffi::export]` would appear in the Swift and Kotlin output while being absent from the device library.
- **Android build**: `build_android.sh` temporarily modifies `Cargo.toml` crate-type and removes `example/main.rs` during build — don't run concurrent builds.
- **Android bindings**: Keep `bindings/android/lib/src/main/jniLibs/` untracked. GitHub Actions generates the JNI libraries before publishing the Android package.

## Native abort hazards

Kotlin and Swift reach this library through UniFFI, which catches a panic on the calling thread and raises Kotlin `InternalException` / a Swift `rustPanic` error. Anything else can kill the app. When changing code the apps reach:

- Run spawned tasks with `ffi_guard::run_on_runtime` (or `run_on_runtime_or` for plain return values), never `.await.unwrap()` on a `JoinHandle`.
- Run blocking work with `ffi_guard::run_blocking`, never a bare `spawn_blocking`. Wrap a `std::thread` body in `catch_unwind` and report the panic to whoever waits on the thread, and wrap calls into native or foreign callbacks (a UniFFI `with_foreign` listener included) with `ffi_guard::catch_panic`. Map each failure to the function's error type.
- When a foreign callback has no error to return, map its panic to the value the caller reads as a failure or a cancel, never to one it would accept as an answer (an empty PIN, `PassphraseResponse::Standard`, a guessed chunk size).
- Never let a panic leave an `extern "C"` / `extern "system"` function: Rust aborts the process.
- Lock shared state with `ffi_guard::lock_or_recover` when the data stays valid after a panic, or map poisoning to a typed error. No `lock().unwrap()`.
- Return a typed error for bad input or persisted data instead of `unwrap`, `expect`, indexing or `parse().unwrap()`. Keep `expect` for invariants the code itself guarantees, and say why in the message.
- Keep `panic = "unwind"` for mobile builds (`scripts/check_panic_unwind.py`).

## Conventions

- Branch naming: `feat/*`, `fix/*`, `chore/*`
