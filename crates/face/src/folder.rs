/// Runs only on the dedicated folder-dialog thread.
#[cfg(windows)]
pub(crate) fn pick() -> anyhow::Result<Option<String>> {
    use windows_sys::Win32::{
        System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED},
        UI::Shell::{
            SHBrowseForFolderW, SHGetPathFromIDListEx, BIF_EDITBOX, BIF_NEWDIALOGSTYLE,
            BIF_RETURNONLYFSDIRS, BROWSEINFOW, GPFIDL_DEFAULT,
        },
    };

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: The guard follows a successful apartment initialization.
            unsafe {
                CoUninitialize();
            }
        }
    }

    // SAFETY: This worker owns its COM apartment. The title and display-name
    // buffers remain live for the modal call. The returned PIDL is freed after
    // copying its path, before the apartment guard is dropped.
    unsafe {
        anyhow::ensure!(
            CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) >= 0,
            "Could not initialize the folder dialog."
        );
        let _apartment = Apartment;
        let title: Vec<u16> = "Choose the workspace folder to trust\0"
            .encode_utf16()
            .collect();
        let mut display_name = [0_u16; 260];
        let info = BROWSEINFOW {
            pszDisplayName: display_name.as_mut_ptr(),
            lpszTitle: title.as_ptr(),
            ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX,
            ..Default::default()
        };
        let folder = SHBrowseForFolderW(&info);
        if folder.is_null() {
            return Ok(None);
        }
        let mut path = vec![0_u16; 32_768];
        let copied =
            SHGetPathFromIDListEx(folder, path.as_mut_ptr(), path.len() as u32, GPFIDL_DEFAULT);
        CoTaskMemFree(folder.cast());
        anyhow::ensure!(copied != 0, "Could not read the chosen folder path.");
        let end = path
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(path.len());
        Ok(Some(String::from_utf16(&path[..end])?))
    }
}

#[cfg(not(windows))]
pub(crate) fn pick() -> anyhow::Result<Option<String>> {
    anyhow::bail!("Folder browsing is available on Windows.")
}
