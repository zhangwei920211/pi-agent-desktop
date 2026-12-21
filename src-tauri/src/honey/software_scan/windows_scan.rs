use super::{cross_scan::Scan, InstalledSoftwareCandidate, SoftwareSource};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use windows::core::{w, Interface, HSTRING, PCWSTR};
use windows::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetFileVersionInfoSizeW, GetFileVersionInfoW, GetLogicalDrives, VerQueryValueW,
    VS_FIXEDFILEINFO,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STGM_READ,
};
use windows::Win32::System::WindowsProgramming::DRIVE_FIXED;
use windows::Win32::UI::Shell::{
    FOLDERID_CommonStartMenu, FOLDERID_Desktop, FOLDERID_PublicDesktop, FOLDERID_StartMenu,
    IShellLinkW, SHGetKnownFolderPath, ShellLink, KF_FLAG_DONT_VERIFY,
};

pub(super) fn fixed_drives() -> Vec<PathBuf> {
    // SAFETY: GetLogicalDrives takes no arguments and returns a bit mask.
    let mask = unsafe { GetLogicalDrives() };
    (0..26)
        .filter(|i| mask & (1 << i) != 0)
        .filter_map(|i| {
            let letter = b'A' + i;
            let root = [u16::from(letter), 58, 92, 0];
            // SAFETY: root is a live nul-terminated drive root for this call.
            (unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_FIXED)
                .then(|| PathBuf::from(OsString::from_wide(&root[..3])))
        })
        .collect()
}

fn shortcut_target(path: &Path) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    // SAFETY: the caller holds this thread's initialized apartment. COM interfaces
    // stay local, the input is nul-terminated and GetPath borrows the sized slice.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let file: IPersistFile = link.cast().ok()?;
        file.Load(&HSTRING::from(path.as_os_str()), STGM_READ)
            .ok()?;
        link.GetPath(&mut buffer, std::ptr::null_mut(), 0).ok()?;
    }
    let len = buffer.iter().position(|unit| *unit == 0)?;
    let path = PathBuf::from(OsString::from_wide(&buffer[..len]));
    (path.is_absolute() && !path.to_string_lossy().starts_with(r"\\") && is_exe(&path))
        .then_some(path)
}

struct Apartment(std::marker::PhantomData<*mut ()>);

impl Apartment {
    fn enter() -> windows::core::Result<Self> {
        // SAFETY: initialization and the guard's Drop run on the same thread.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: constructed only after successful CoInitializeEx and never sent.
        unsafe { CoUninitialize() };
    }
}

pub(super) fn shortcuts(scan: &mut Scan, rows: &mut Vec<InstalledSoftwareCandidate>) {
    let Ok(_apartment) = Apartment::enter() else {
        return;
    };
    use SoftwareSource::{ShortcutDesktop, ShortcutStartMenu};
    for (folder, source) in [
        (FOLDERID_StartMenu, ShortcutStartMenu),
        (FOLDERID_CommonStartMenu, ShortcutStartMenu),
        (FOLDERID_Desktop, ShortcutDesktop),
        (FOLDERID_PublicDesktop, ShortcutDesktop),
    ] {
        if scan.stopped() {
            break;
        }
        // SAFETY: known folder GUID lives across the call. Copy the returned
        // nul-terminated string before releasing its allocation with CoTaskMemFree.
        let root = unsafe {
            let Ok(ptr) = SHGetKnownFolderPath(&folder, KF_FLAG_DONT_VERIFY, None) else {
                continue;
            };
            let path = PathBuf::from(OsString::from_wide(ptr.as_wide()));
            CoTaskMemFree(Some(ptr.0.cast()));
            path
        };
        scan.walk(&root, true, |scan, path| {
            if !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
            {
                return;
            }
            if let Some(exe) = shortcut_target(path) {
                if let Some(row) = candidate(&exe, path, source, file_version(&exe)) {
                    scan.found(rows, row);
                }
            }
        });
    }
}

fn file_version(path: &Path) -> Option<String> {
    let name = HSTRING::from(path.as_os_str());
    // SAFETY: name is nul-terminated. The API writes at most size bytes to
    // the backing buffer. Query the root and copy a fixed record while it is live.
    let info = unsafe {
        let size = GetFileVersionInfoSizeW(&name, None);
        if size == 0 || size > 16 * 1024 * 1024 {
            return None;
        }
        let mut bytes = vec![0u8; size as usize];
        GetFileVersionInfoW(&name, None, size, bytes.as_mut_ptr().cast()).ok()?;
        let mut ptr = std::ptr::null_mut();
        let mut length = 0;
        if !VerQueryValueW(bytes.as_ptr().cast(), w!("\\"), &mut ptr, &mut length).as_bool()
            || ptr.is_null()
            || (length as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        ptr.cast::<VS_FIXEDFILEINFO>().read_unaligned()
    };
    let (hi, lo) = (info.dwFileVersionMS, info.dwFileVersionLS);
    (info.dwSignature == 0xfeef04bd)
        .then(|| format!("{}.{}.{}.{}", hi >> 16, hi & 65535, lo >> 16, lo & 65535))
}

fn is_exe(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        && !path.file_stem().is_some_and(|name| {
            name.to_string_lossy()
                .to_ascii_lowercase()
                .starts_with("uninst")
        })
}

// Read only the DOS header and the prefix through OptionalHeader.Subsystem (PE32 and PE32+).
fn gui_exe(path: &Path) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let mut dos = [0; 64];
    file.read_exact(&mut dos)?;
    if &dos[..2] != b"MZ" {
        return Ok(false);
    }
    let offset = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]);
    file.seek(SeekFrom::Start(u64::from(offset)))?;
    let mut pe = [0; 94];
    file.read_exact(&mut pe)?;
    Ok(&pe[..4] == b"PE\0\0"
        && u16::from_le_bytes([pe[20], pe[21]]) >= 70
        && pe[23] & 0x20 == 0
        && matches!(u16::from_le_bytes([pe[24], pe[25]]), 0x10b | 0x20b)
        && u16::from_le_bytes([pe[92], pe[93]]) == 2)
}

fn install_marker(scan: &mut Scan, directory: &Path) -> io::Result<bool> {
    for item in std::fs::read_dir(directory)? {
        if scan.stopped() {
            break;
        }
        let item = match item {
            Ok(item) => item,
            Err(err) => {
                scan.skipped(err.kind());
                continue;
            }
        };
        let name = item.file_name().to_string_lossy().to_ascii_lowercase();
        if matches!(name.as_str(), "help" | "docs")
            || name.starts_with("uninst")
            || name.ends_with(".dll")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn drive_candidate(scan: &mut Scan, path: &Path) -> Option<InstalledSoftwareCandidate> {
    if !is_exe(path)
        || !gui_exe(path)
            .inspect_err(|err| scan.skipped(err.kind()))
            .ok()?
    {
        return None;
    }
    let version = file_version(path);
    if version.is_none()
        && !install_marker(scan, path.parent()?)
            .inspect_err(|err| scan.skipped(err.kind()))
            .ok()?
    {
        return None;
    }
    candidate(path, path, SoftwareSource::FixedDriveHeuristic, version)
}

fn candidate(
    exe: &Path,
    name: &Path,
    source: SoftwareSource,
    version: Option<String>,
) -> Option<InstalledSoftwareCandidate> {
    Some(InstalledSoftwareCandidate {
        display_name: name.file_stem()?.to_string_lossy().into_owned(),
        version: version.unwrap_or_else(|| "unknown".into()),
        publisher: None,
        install_dir: Some(exe.parent()?.to_string_lossy().into_owned()),
        executable_path: Some(exe.to_string_lossy().into_owned()),
        source,
        candidate_id: uuid::Uuid::new_v4().to_string(),
        normalized_name_hint: String::new(),
        version_discrepancy_json: None,
    })
}

#[cfg(test)]
#[test]
fn native_shortcut_round_trip_never_launches_target() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("Fixture App.exe");
    let shortcut = dir.path().join("Fixture.lnk");
    std::fs::write(&target, b"fixture")?;
    let _apartment = Apartment::enter()?;
    // SAFETY: the COM guard outlives both interfaces; both strings are owned
    // during their calls. Save writes only the temporary fixture.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target.as_os_str()))?;
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(shortcut.as_os_str()), true)?;
    }
    assert_eq!(shortcut_target(&shortcut), Some(target));
    std::fs::write(&shortcut, b"invalid link")?;
    assert_eq!(shortcut_target(&shortcut), None);
    Ok(())
}

#[cfg(test)]
#[test]
fn pe_subsystem_distinguishes_gui_from_console_and_malformed_files() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("app.exe");
    let mut bytes = [0u8; 256];
    bytes[..2].copy_from_slice(b"MZ");
    bytes[60] = 64;
    bytes[64..68].copy_from_slice(b"PE\0\0");
    bytes[84] = 96;
    bytes[88..90].copy_from_slice(&0x10bu16.to_le_bytes());
    bytes[156] = 2;
    std::fs::write(&path, bytes)?;
    assert!(gui_exe(&path)?);
    bytes[156] = 3;
    std::fs::write(&path, bytes)?;
    assert!(!gui_exe(&path)?);
    std::fs::write(&path, [0; 64])?;
    assert!(!gui_exe(&path)?);
    Ok(())
}
