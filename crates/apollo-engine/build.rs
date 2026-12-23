fn main() {
    // Build provenance. Nothing published let anyone tell which commit a
    // running daemon came from: `strings` finds nothing, and the fields added
    // by a change are plain struct members that leave no literal. Verifying a
    // deploy meant inferring from timestamps. `git describe` is best-effort —
    // a source tarball with no git metadata is not a build failure.
    let commit = std::process::Command::new("git")
        .args(["describe", "--always", "--dirty", "--abbrev=12"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=APOLLO_BUILD_COMMIT={commit}");
    // Re-run when HEAD moves, or the marker goes stale on the next build.
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs/heads");

    // Only compile the C bridges on macOS.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let sdk_path = std::process::Command::new("xcrun")
            .args(["--show-sdk-path"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|_| "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk".into());

        // ── IOReport bridge ──────────────────────────────────────────────
        cc::Build::new()
            .file("native/ioreport_bridge.c")
            // Objective-C blocks runtime (required by IOReportIterate callback).
            // On macOS/Clang, -fblocks is supported natively; libSystem.dylib
            // provides the blocks runtime, so no extra -lBlocksRuntime needed.
            .flag("-fblocks")
            .flag("-O2")
            // CoreFoundation types are used in the bridge header.
            .flag("-isysroot")
            .flag(&sdk_path)
            .compile("ioreport_bridge");

        // Link the IOReport private dylib (present at /usr/lib/libIOReport.dylib
        // on macOS 12+ with Apple Silicon).
        println!("cargo:rustc-link-lib=dylib=IOReport");
        println!("cargo:rustc-link-search=native=/usr/lib");

        // CoreFoundation is required for CFStringRef, CFDictionaryRef, etc.
        println!("cargo:rustc-link-lib=framework=CoreFoundation");

        // Re-run if the bridge C file changes.
        println!("cargo:rerun-if-changed=native/ioreport_bridge.c");

        cc::Build::new()
            .file("native/foreground_observer.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .flag("-isysroot")
            .flag(&sdk_path)
            .compile("foreground_observer");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rerun-if-changed=native/foreground_observer.m");

        // ── SMC bridge ───────────────────────────────────────────────────
        cc::Build::new()
            .file("native/smc_bridge.c")
            .flag("-O2")
            .flag("-isysroot")
            .flag(&sdk_path)
            .compile("smc_bridge");

        // IOKit is already linked by ioreport_bridge (framework = IOKit).
        // Adding it here is harmless (linker deduplicates).
        println!("cargo:rustc-link-lib=framework=IOKit");
        println!("cargo:rerun-if-changed=native/smc_bridge.c");

        // ── CoreAudio (used by coreaudio_active.rs) ─────────────────────
        // AudioObjectGetPropertyData lives in CoreAudio.framework.
        println!("cargo:rustc-link-lib=framework=CoreAudio");

        // ── Metal GPU imagination bridge ────────────────────────────────
        // The control loop stays in Rust/CPU. This bridge owns one Metal
        // compute pipeline used by the asynchronous Monte Carlo advisor.
        cc::Build::new()
            .file("native/gpu_imagination_bridge.mm")
            .flag("-fobjc-arc")
            .flag("-O2")
            .flag("-isysroot")
            .flag(&sdk_path)
            .compile("gpu_imagination_bridge");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=Metal");
        println!("cargo:rustc-link-lib=dylib=c++");
        println!("cargo:rerun-if-changed=native/gpu_imagination_bridge.mm");

        // ── Core ML temporal predictor bridge ───────────────────────────
        // The model is optional. The bridge reports Core ML as unavailable
        // unless an env-provided model passes its schema and model hashes.
        cc::Build::new()
            .file("native/coreml_predictor_bridge.mm")
            .flag("-fobjc-arc")
            .flag("-std=c++17")
            .flag("-O2")
            .flag("-isysroot")
            .flag(&sdk_path)
            .compile("apollo_coreml_predictor_bridge");
        println!("cargo:rustc-link-lib=framework=CoreML");
        println!("cargo:rerun-if-changed=native/coreml_predictor_bridge.mm");
    }
}
