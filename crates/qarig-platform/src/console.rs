//! Text that programs print.

use std::borrow::Cow;

/// `bytes` as text: UTF-8 where it is, otherwise what the machine's console uses, as many
/// Windows programs still write (GBK on a Chinese Windows). What neither can read becomes `\u{fffd}`.
pub fn console_text(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Cow::Borrowed(text),
        Err(_) => {
            imp::decode(bytes, None).map_or_else(|| String::from_utf8_lossy(bytes), Cow::Owned)
        }
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Globalization::{CP_OEMCP, MultiByteToWideChar};

    /// `bytes` in `code_page`, by default the console's.
    pub(super) fn decode(bytes: &[u8], code_page: Option<u32>) -> Option<String> {
        let code_page = code_page.unwrap_or(CP_OEMCP);
        let length = i32::try_from(bytes.len()).ok().filter(|n| *n > 0)?;
        // SAFETY: the input is `length` bytes long; without an output buffer only the size needed
        // is returned.
        let needed = unsafe {
            MultiByteToWideChar(
                code_page,
                0,
                bytes.as_ptr(),
                length,
                std::ptr::null_mut(),
                0,
            )
        };
        let mut wide = vec![0u16; usize::try_from(needed).ok().filter(|n| *n > 0)?];
        // SAFETY: the output buffer has the `needed` units the first call asked for.
        let written = unsafe {
            MultiByteToWideChar(
                code_page,
                0,
                bytes.as_ptr(),
                length,
                wide.as_mut_ptr(),
                needed,
            )
        };
        wide.truncate(usize::try_from(written).ok().filter(|n| *n > 0)?);
        Some(String::from_utf16_lossy(&wide))
    }
}

#[cfg(not(windows))]
mod imp {
    pub(super) fn decode(_bytes: &[u8], _code_page: Option<u32>) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf_8_stays_as_it_is() {
        assert_eq!(console_text("拒绝访问 é".as_bytes()), "拒绝访问 é");
        assert_eq!(console_text(b""), "");
        // Whatever the machine's console uses, this is text and no error.
        assert!(!console_text(b"a \xbe\xdc b").is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_chinese_console_is_understood() {
        let denied = b"\xbe\xdc\xbe\xf8\xb7\xc3\xce\xca\xa1\xa3";
        assert_eq!(
            imp::decode(denied, Some(936)).as_deref(),
            Some("拒绝访问。")
        );
    }
}
