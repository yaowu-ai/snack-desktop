fn main() {
    configure_default_locale();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SNACK_DESKTOP_BASE_UA");
    println!("cargo:rerun-if-env-changed=SNACK_DESKTOP_VERSION");

    let version = std::env::var("SNACK_DESKTOP_VERSION")
        .or_else(|_| std::env::var("CARGO_PKG_VERSION"))
        .unwrap_or_else(|_| "0.1.0".to_string());

    let platform = match std::env::var("CARGO_CFG_TARGET_OS") {
        Ok(value) => match value.as_str() {
            "windows" => "windows".to_string(),
            "macos" => "macos".to_string(),
            "linux" => "linux".to_string(),
            "android" => "android".to_string(),
            "ios" => "ios".to_string(),
            other => other.to_string(),
        },
        Err(_) => "unknown".to_string(),
    };

    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH") {
        Ok(value) => match value.as_str() {
            "x86_64" => "x64".to_string(),
            "x86" | "i686" => "x86".to_string(),
            "aarch64" => "arm64".to_string(),
            "arm" => "arm".to_string(),
            other => other.to_string(),
        },
        Err(_) => "unknown".to_string(),
    };

    let default_base_ua = match platform.as_str() {
        "macos" => "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
        "windows" => "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36",
        "linux" => "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36",
        _ => "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36",
    };
    let base_ua = std::env::var("SNACK_DESKTOP_BASE_UA")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default_base_ua.to_string());

    println!("cargo:rustc-env=SNACK_DESKTOP_VERSION={version}");
    println!("cargo:rustc-env=SNACK_DESKTOP_BASE_UA={base_ua}");
    println!("cargo:rustc-env=SNACK_DESKTOP_PLATFORM={platform}");
    println!("cargo:rustc-env=SNACK_DESKTOP_ARCH={arch}");

    // The screencapturekit Swift bridge links libswift_Concurrency.dylib,
    // which macOS resolves from the dyld shared cache at /usr/lib/swift.
    #[cfg(target_os = "macos")]
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        build_macos_notification();
        build_macos_calendar();
        build_audio_tap();
        build_file_preview();
        build_media_preview();
        build_macos_ocr();
        build_macos_network_monitor();
        build_macos_webview_recovery();
    }
    tauri_build::build()
}

fn build_media_preview() {
    use std::{path::PathBuf, process::Command};
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    println!("cargo:rerun-if-changed=src/media_preview.m");
    let object = out.join("media_preview.o");
    assert!(Command::new("xcrun")
        .args([
            "clang",
            "-fobjc-arc",
            "-fblocks",
            "-arch",
            arch,
            "-mmacosx-version-min=12.3",
            "-Wall",
            "-Werror",
            "-c",
            "src/media_preview.m",
            "-o"
        ])
        .arg(&object)
        .status()
        .expect("compile native media preview")
        .success());
    assert!(Command::new("xcrun")
        .args(["ar", "crs"])
        .arg(out.join("libsnack_media_preview.a"))
        .arg(object)
        .status()
        .expect("archive native media preview")
        .success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=snack_media_preview");
    println!("cargo:rustc-link-lib=framework=AVKit");
    println!("cargo:rustc-link-lib=framework=AVFoundation");
    println!("cargo:rustc-link-lib=framework=QuartzCore");
    println!("cargo:rustc-link-lib=framework=AppKit");
}

fn build_macos_ocr() {
    use std::{path::PathBuf, process::Command};
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    println!("cargo:rerun-if-changed=src/msgdb/ocr_macos.m");
    let object = out.join("ocr_macos.o");
    assert!(Command::new("xcrun")
        .args([
            "clang",
            "-fobjc-arc",
            "-fblocks",
            "-arch",
            arch,
            "-mmacosx-version-min=12.3",
            "-Wall",
            "-Werror",
            "-c",
            "src/msgdb/ocr_macos.m",
            "-o"
        ])
        .arg(&object)
        .status()
        .expect("compile macos vision ocr bridge")
        .success());
    assert!(Command::new("xcrun")
        .args(["ar", "crs"])
        .arg(out.join("libsnack_macos_ocr.a"))
        .arg(object)
        .status()
        .expect("archive macos vision ocr bridge")
        .success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=snack_macos_ocr");
    println!("cargo:rustc-link-lib=framework=Vision");
    println!("cargo:rustc-link-lib=framework=ImageIO");
    println!("cargo:rustc-link-lib=framework=CoreGraphics");
    println!("cargo:rustc-link-lib=framework=Foundation");
}

fn build_file_preview() {
    use std::{path::PathBuf, process::Command};
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    println!("cargo:rerun-if-changed=src/file_preview.m");
    let object = out.join("file_preview.o");
    assert!(Command::new("xcrun")
        .args([
            "clang",
            "-fobjc-arc",
            "-arch",
            arch,
            "-mmacosx-version-min=12.3",
            "-Wall",
            "-Werror",
            "-c",
            "src/file_preview.m",
            "-o"
        ])
        .arg(&object)
        .status()
        .expect("compile native preview")
        .success());
    assert!(Command::new("xcrun")
        .args(["ar", "crs"])
        .arg(out.join("libsnack_file_preview.a"))
        .arg(object)
        .status()
        .expect("archive native preview")
        .success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=snack_file_preview");
    println!("cargo:rustc-link-lib=framework=Quartz");
    println!("cargo:rustc-link-lib=framework=AppKit");
}

fn configure_default_locale() {
    println!("cargo:rerun-if-env-changed=NEXT_PUBLIC_DEFAULT_LOCALE");
    println!("cargo:rerun-if-env-changed=SNACK_REGION");
    println!("cargo:rerun-if-changed=../.env.domestic");
    println!("cargo:rerun-if-changed=../.env.global");
    let region = std::env::var("SNACK_REGION").unwrap_or_else(|_| "domestic".into());
    let source = match region.as_str() {
        "domestic" => include_str!("../.env.domestic"),
        "global" => include_str!("../.env.global"),
        _ => panic!("SNACK_REGION must be domestic or global"),
    };
    let locale = std::env::var("NEXT_PUBLIC_DEFAULT_LOCALE").unwrap_or_else(|_| {
        source
            .lines()
            .find_map(|line| line.strip_prefix("NEXT_PUBLIC_DEFAULT_LOCALE="))
            .expect("locale env configuration")
            .trim()
            .into()
    });
    assert!(
        matches!(locale.as_str(), "zh" | "en"),
        "NEXT_PUBLIC_DEFAULT_LOCALE must be zh or en"
    );
    println!("cargo:rustc-env=NEXT_PUBLIC_DEFAULT_LOCALE={locale}");
}

fn build_audio_tap() {
    use std::{path::PathBuf, process::Command};
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        other => panic!("unsupported macOS architecture: {other:?}"),
    };
    println!("cargo:rerun-if-changed=src/meeting/audio_tap.m");
    let object = out.join("audio_tap.o");
    assert!(Command::new("xcrun")
        .args([
            "clang",
            "-fobjc-arc",
            "-fblocks",
            "-arch",
            arch,
            "-mmacosx-version-min=12.3",
            "-Wall",
            "-Werror",
            "-c",
            "src/meeting/audio_tap.m",
            "-o",
        ])
        .arg(&object)
        .status()
        .expect("compile Core Audio tap")
        .success());
    assert!(Command::new("xcrun")
        .args(["ar", "crs"])
        .arg(out.join("libsnack_audio_tap.a"))
        .arg(object)
        .status()
        .expect("archive Core Audio tap")
        .success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=snack_audio_tap");
    println!("cargo:rustc-link-lib=framework=CoreAudio");
    println!("cargo:rustc-link-lib=framework=Foundation");
}

fn build_macos_notification() {
    use std::{path::PathBuf, process::Command};

    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    let object = out.join("macos_notification.o");
    println!("cargo:rerun-if-changed=src/macos_notification.m");
    assert!(Command::new("xcrun")
        .args(["clang", "-fobjc-arc", "-fblocks", "-arch", arch,
            "-mmacosx-version-min=10.15", "-Wall", "-Werror", "-c",
            "src/macos_notification.m", "-o"])
        .arg(&object).status().expect("compile macOS notification bridge").success());
    assert!(Command::new("xcrun").args(["ar", "crs"])
        .arg(out.join("libsnack_macos_notification.a")).arg(&object)
        .status().expect("archive macOS notification bridge").success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=snack_macos_notification");
    println!("cargo:rustc-link-lib=framework=UserNotifications");
}

fn build_macos_calendar() {
    use std::{path::PathBuf, process::Command};

    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    let object = out.join("macos_calendar.o");
    println!("cargo:rerun-if-changed=src/macos_calendar.m");
    assert!(Command::new("xcrun")
        .args(["clang", "-fobjc-arc", "-fblocks", "-arch", arch,
            "-mmacosx-version-min=10.15", "-Wall", "-Werror", "-c",
            "src/macos_calendar.m", "-o"])
        .arg(&object).status().expect("compile macOS calendar bridge").success());
    assert!(Command::new("xcrun").args(["ar", "crs"])
        .arg(out.join("libsnack_macos_calendar.a")).arg(&object)
        .status().expect("archive macOS calendar bridge").success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=snack_macos_calendar");
    println!("cargo:rustc-link-lib=framework=EventKit");
}

fn build_macos_network_monitor() {
    use std::{path::PathBuf, process::Command};

    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    let object = out.join("network_monitor_macos.o");
    println!("cargo:rerun-if-changed=src/network_monitor_macos.m");
    assert!(Command::new("xcrun")
        .args([
            "clang",
            "-fobjc-arc",
            "-fblocks",
            "-arch",
            arch,
            "-mmacosx-version-min=10.15",
            "-Wall",
            "-Werror",
            "-c",
            "src/network_monitor_macos.m",
            "-o",
        ])
        .arg(&object)
        .status()
        .expect("compile macOS network monitor bridge")
        .success());
    assert!(Command::new("xcrun")
        .args(["ar", "crs"])
        .arg(out.join("libsnack_macos_network_monitor.a"))
        .arg(&object)
        .status()
        .expect("archive macOS network monitor bridge")
        .success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=snack_macos_network_monitor");
    println!("cargo:rustc-link-lib=framework=Network");
}

fn build_macos_webview_recovery() {
    use std::{path::PathBuf, process::Command};

    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    let object = out.join("macos_webview_recovery.o");
    println!("cargo:rerun-if-changed=src/macos_webview_recovery.m");
    assert!(Command::new("xcrun")
        .args([
            "clang",
            "-fobjc-arc",
            "-fblocks",
            "-arch",
            arch,
            "-mmacosx-version-min=10.15",
            "-Wall",
            "-Werror",
            "-c",
            "src/macos_webview_recovery.m",
            "-o",
        ])
        .arg(&object)
        .status()
        .expect("compile macOS webview recovery proxy")
        .success());
    assert!(Command::new("xcrun")
        .args(["ar", "crs"])
        .arg(out.join("libsnack_macos_webview_recovery.a"))
        .arg(&object)
        .status()
        .expect("archive macOS webview recovery proxy")
        .success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=snack_macos_webview_recovery");
    println!("cargo:rustc-link-lib=framework=WebKit");
    println!("cargo:rustc-link-lib=framework=Foundation");
}
