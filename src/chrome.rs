//! What pages are told about the browser: Google Chrome's.
//!
//! Chromium built as CEF names itself only "Chromium" in its client hints
//! (`Sec-CH-UA`, `navigator.userAgentData`) while its user agent says
//! Chrome, and bot checks (Imperva's, for one) turn such browsers away.
//! Each page overrides them with what Google Chrome of the same version
//! sends: [`user_agent_override`].

use serde_json::{Value, json};

/// The `Emulation.setUserAgentOverride` parameters that make a page's
/// client hints Google Chrome's, for the Chromium version pages run.
pub(crate) fn user_agent_override() -> Value {
    let major = cef::sys::CHROME_VERSION_MAJOR as u32;
    let full = crate::chromium_version();
    let platform = Platform::current();
    json!({
        "userAgent": user_agent(major, platform.user_agent),
        "userAgentMetadata": {
            "brands": brands(major, &major.to_string(), false),
            "fullVersionList": brands(major, full, true),
            "fullVersion": full,
            "platform": platform.name,
            "platformVersion": platform.version,
            "architecture": platform.architecture,
            "bitness": platform.bitness,
            "model": "",
            "mobile": false,
            "wow64": false,
            "formFactors": ["Desktop"],
        },
    })
}

/// Chrome's reduced user agent, as CEF sends it.
fn user_agent(major: u32, os: &str) -> String {
    format!(
        "Mozilla/5.0 ({os}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    )
}

/// Chrome's brand list, in Chrome's order: a GREASE brand, Chromium and
/// Google Chrome, each at `version`, shuffled by the major version
/// (`GenerateBrandVersionList`). With `full` versions the GREASE brand's
/// is in four parts too ("24.0.0.0").
fn brands(major: u32, version: &str, full: bool) -> Value {
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let (grease_brand, grease_major) = grease(major);
    let grease_version = if full {
        format!("{grease_major}.0.0.0")
    } else {
        grease_major.to_string()
    };
    let list = [
        (grease_brand, grease_version),
        ("Chromium".to_string(), version.to_string()),
        ("Google Chrome".to_string(), version.to_string()),
    ];
    let order = ORDERS[major as usize % ORDERS.len()];
    let mut shuffled = vec![Value::Null; 3];
    for (slot, (brand, version)) in order.into_iter().zip(list) {
        shuffled[slot] = json!({ "brand": brand, "version": version });
    }
    Value::Array(shuffled)
}

/// Chromium's GREASE brand and its version for a major version
/// (`GetGreasedUserAgentBrandVersion`), e.g. `Not.A/Brand` 24 for 158.
fn grease(major: u32) -> (String, &'static str) {
    const CHARS: [char; 11] = [' ', '(', ':', '-', '.', '/', ')', ';', '=', '?', '_'];
    const VERSIONS: [&str; 3] = ["8", "99", "24"];
    let seed = major as usize;
    let brand = format!(
        "Not{}A{}Brand",
        CHARS[seed % CHARS.len()],
        CHARS[(seed + 1) % CHARS.len()]
    );
    (brand, VERSIONS[seed % VERSIONS.len()])
}

/// What Chrome says of the system it runs on.
struct Platform {
    /// In the user agent string.
    user_agent: &'static str,
    /// `Sec-CH-UA-Platform`.
    name: &'static str,
    /// `Sec-CH-UA-Platform-Version`.
    version: String,
    architecture: &'static str,
    bitness: &'static str,
}

impl Platform {
    fn current() -> Self {
        let architecture = if cfg!(any(target_arch = "aarch64", target_arch = "arm")) {
            "arm"
        } else {
            "x86"
        };
        let bitness = if cfg!(target_pointer_width = "64") {
            "64"
        } else {
            "32"
        };
        #[cfg(target_os = "windows")]
        let (user_agent, name, version) = (
            "Windows NT 10.0; Win64; x64",
            "Windows",
            windows_platform_version(),
        );
        #[cfg(target_os = "macos")]
        let (user_agent, name, version) = (
            "Macintosh; Intel Mac OS X 10_15_7",
            "macOS",
            macos_platform_version(),
        );
        // Chrome on Linux leaves the version empty.
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let (user_agent, name, version) = ("X11; Linux x86_64", "Linux", String::new());
        Self {
            user_agent,
            name,
            version,
            architecture,
            bitness,
        }
    }
}

/// The OS version as Chrome reports it on macOS: `major.minor.patch`.
#[cfg(target_os = "macos")]
fn macos_platform_version() -> String {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: the name is NUL-terminated and `len` is `buf`'s size.
    let ok = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } == 0;
    let text = if ok {
        String::from_utf8_lossy(&buf[..len])
            .trim_end_matches('\0')
            .to_string()
    } else {
        String::new()
    };
    three_part_version(&text)
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn three_part_version(text: &str) -> String {
    let mut parts: Vec<u32> = text
        .split('.')
        .map_while(|p| p.trim().parse().ok())
        .collect();
    parts.resize(3, 0);
    format!("{}.{}.{}", parts[0], parts[1], parts[2])
}

/// The Universal API contract version, which Chrome reports as Windows'
/// platform version (13 and up on Windows 11, below on Windows 10).
#[cfg(target_os = "windows")]
fn windows_platform_version() -> String {
    use windows::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
    };
    use windows::core::w;
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: `value` holds a DWORD and `size` says so.
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\WindowsRuntime\\WellKnownContracts"),
            w!("Windows.Foundation.UniversalApiContract"),
            RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
            None,
            Some((&raw mut value).cast::<std::ffi::c_void>()),
            Some(&raw mut size),
        )
    };
    if result.is_ok() && value != 0 {
        format!("{}.{}.0", value >> 16, value & 0xffff)
    } else {
        "0.0.0".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &Value) -> Vec<(&str, &str)> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|b| (b["brand"].as_str().unwrap(), b["version"].as_str().unwrap()))
            .collect()
    }

    #[test]
    fn chrome_158_brands_are_chromes() {
        // What CEF 158 sends without its Google Chrome brand is
        // `"Not.A/Brand";v="24", "Chromium";v="158"`.
        assert_eq!(grease(158), ("Not.A/Brand".to_string(), "24"));
        assert_eq!(
            names(&brands(158, "158", false)),
            [
                ("Chromium", "158"),
                ("Not.A/Brand", "24"),
                ("Google Chrome", "158")
            ]
        );
        assert_eq!(
            names(&brands(158, "158.0.8127.108", true)),
            [
                ("Chromium", "158.0.8127.108"),
                ("Not.A/Brand", "24.0.0.0"),
                ("Google Chrome", "158.0.8127.108"),
            ]
        );
    }

    #[test]
    fn brands_follow_chromes_shuffle() {
        // Google Chrome 131: `"Google Chrome";v="131", "Chromium";v="131",
        // "Not_A Brand";v="24"`.
        assert_eq!(
            names(&brands(131, "131", false)),
            [
                ("Google Chrome", "131"),
                ("Chromium", "131"),
                ("Not_A Brand", "24")
            ]
        );
        // Google Chrome 120: `"Not_A Brand";v="8", "Chromium";v="120",
        // "Google Chrome";v="120"`.
        assert_eq!(
            names(&brands(120, "120", false)),
            [
                ("Not_A Brand", "8"),
                ("Chromium", "120"),
                ("Google Chrome", "120")
            ]
        );
    }

    #[test]
    fn override_names_this_chromium() {
        let o = user_agent_override();
        let major = cef::sys::CHROME_VERSION_MAJOR;
        let ua = o["userAgent"].as_str().unwrap();
        assert!(ua.contains(&format!("Chrome/{major}.0.0.0 ")), "{ua}");
        let full = names(&o["userAgentMetadata"]["fullVersionList"])
            .into_iter()
            .find(|(b, _)| *b == "Google Chrome")
            .unwrap()
            .1
            .to_string();
        assert_eq!(full, crate::chromium_version());
    }

    #[test]
    fn versions_have_three_parts() {
        assert_eq!(three_part_version("15.1"), "15.1.0");
        assert_eq!(three_part_version("14.6.1"), "14.6.1");
        assert_eq!(three_part_version(""), "0.0.0");
    }
}
