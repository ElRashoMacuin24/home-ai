/// Reads at most 64 Ki UTF-16 code units. Field insertion applies its own tighter
/// byte limit and preserves the text editor's current selection and caret.
#[cfg(windows)]
pub(crate) fn read_text() -> anyhow::Result<Option<String>> {
    use windows_sys::Win32::{
        Foundation::HGLOBAL,
        System::{
            DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard},
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        },
    };

    struct Clipboard;
    impl Drop for Clipboard {
        fn drop(&mut self) {
            // SAFETY: This guard exists only after a successful OpenClipboard.
            unsafe {
                CloseClipboard();
            }
        }
    }

    struct LockedText(HGLOBAL);
    impl Drop for LockedText {
        fn drop(&mut self) {
            // SAFETY: This guard owns one successful GlobalLock on this handle.
            unsafe {
                GlobalUnlock(self.0);
            }
        }
    }

    // SAFETY: A null owner is supported for reading. Guards keep the clipboard
    // open and its allocation locked until the copied String has been created.
    unsafe {
        anyhow::ensure!(
            OpenClipboard(std::ptr::null_mut()) != 0,
            "Clipboard is busy. Try pasting again."
        );
        let _clipboard = Clipboard;
        // CF_UNICODETEXT is the Win32-defined format ID 13.
        let handle = GetClipboardData(13);
        if handle.is_null() {
            return Ok(None);
        }
        let units = (GlobalSize(handle) / std::mem::size_of::<u16>()).min(64 * 1024);
        if units == 0 {
            return Ok(None);
        }
        let pointer = GlobalLock(handle);
        anyhow::ensure!(!pointer.is_null(), "Clipboard text could not be read.");
        let _locked = LockedText(handle);
        let text = std::slice::from_raw_parts(pointer.cast::<u16>(), units);
        let end = text
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(text.len());
        Ok(Some(single_line(&String::from_utf16_lossy(&text[..end]))))
    }
}

#[cfg(not(windows))]
pub(crate) fn read_text() -> anyhow::Result<Option<String>> {
    Ok(None)
}

#[cfg(any(windows, test))]
fn single_line(text: &str) -> String {
    text.replace("\r\n", " ").replace(['\r', '\n', '\t'], " ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn pasted_paragraphs_keep_word_boundaries_in_single_line_fields() {
        assert_eq!(
            super::single_line("Plan for André\r\nThree workers\nDraft\tReview"),
            "Plan for André Three workers Draft Review"
        );
    }
}
