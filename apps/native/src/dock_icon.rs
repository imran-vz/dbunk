//! Gives the Dock the dbunk icon when the binary runs outside an app bundle
//! (`cargo run`, `just run-native`, `just dev-native`). A packaged `.app`
//! already gets it from `CFBundleIconFile`, so nothing is changed there.
//!
//! Like `reduce_motion`, the bridge uses the Objective-C runtime's C entry
//! points. Every call is confined to `macos`.
use std::path::Path;

/// True when `executable` sits in `<name>.app/Contents/MacOS/`.
fn is_bundled(executable: &Path) -> bool {
    let Some(macos) = executable.parent() else {
        return false;
    };
    let Some(contents) = macos.parent() else {
        return false;
    };
    macos.file_name().is_some_and(|name| name == "MacOS")
        && contents.file_name().is_some_and(|name| name == "Contents")
        && contents
            .parent()
            .and_then(Path::extension)
            .is_some_and(|extension| extension == "app")
}

/// Sets the Dock icon for an unbundled run. Must be called on the main thread
/// after the application object exists. Any failure leaves the system default.
pub fn install() {
    let bundled = std::env::current_exe().is_ok_and(|executable| is_bundled(&executable));
    if !bundled {
        platform::set(include_bytes!("../../../backend/icons/icon.png"));
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{c_char, c_void};

    type Id = *mut c_void;
    type Sel = *mut c_void;
    type Class = *mut c_void;

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Class;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
    }

    pub fn set(png: &[u8]) {
        // SAFETY: objc_msgSend is called through the exact type of each
        // method. `dataWithBytes:length:` copies the bytes, `initWithData:`
        // returns nil for undecodable data, and AppKit retains the image it
        // is given. The one `alloc`/`init` reference is intentionally
        // leaked: the icon lives until process exit.
        unsafe {
            let send = std::mem::transmute::<
                unsafe extern "C" fn(),
                unsafe extern "C" fn(Id, Sel) -> Id,
            >(objc_msgSend);
            let send_object = std::mem::transmute::<
                unsafe extern "C" fn(),
                unsafe extern "C" fn(Id, Sel, Id) -> Id,
            >(objc_msgSend);
            let send_bytes = std::mem::transmute::<
                unsafe extern "C" fn(),
                unsafe extern "C" fn(Id, Sel, *const c_void, usize) -> Id,
            >(objc_msgSend);
            let selector = |name: &std::ffi::CStr| sel_registerName(name.as_ptr());

            let data_class = objc_getClass(c"NSData".as_ptr());
            let image_class = objc_getClass(c"NSImage".as_ptr());
            let application_class = objc_getClass(c"NSApplication".as_ptr());
            if data_class.is_null() || image_class.is_null() || application_class.is_null() {
                return;
            }
            let data = send_bytes(
                data_class,
                selector(c"dataWithBytes:length:"),
                png.as_ptr().cast(),
                png.len(),
            );
            if data.is_null() {
                return;
            }
            let image = send_object(
                send(image_class, selector(c"alloc")),
                selector(c"initWithData:"),
                data,
            );
            let application = send(application_class, selector(c"sharedApplication"));
            if image.is_null() || application.is_null() {
                return;
            }
            send_object(application, selector(c"setApplicationIconImage:"), image);
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub fn set(_png: &[u8]) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_executable_inside_an_app_bundle_counts_as_bundled() {
        assert!(is_bundled(Path::new(
            "/Applications/dbunk.app/Contents/MacOS/dbunk-native"
        )));
        // Cargo output, and look-alike paths that are not a bundle layout.
        assert!(!is_bundled(Path::new(
            "/repo/apps/native/target/release/dbunk-native"
        )));
        assert!(!is_bundled(Path::new("/tmp/dbunk.app/dbunk-native")));
        assert!(!is_bundled(Path::new(
            "/tmp/dbunk/Contents/MacOS/dbunk-native"
        )));
        assert!(!is_bundled(Path::new("dbunk-native")));
    }

    #[test]
    fn embedded_icon_is_a_png() {
        let png: &[u8] = include_bytes!("../../../backend/icons/icon.png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
