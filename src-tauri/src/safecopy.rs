//! Shared safe-write helpers for copies onto USB drives / user folders (Overseer R5):
//! - every folder we create or walk through under the target root must be a real directory
//!   (no symlinks, no junctions/reparse points), and the final path must still be under the root;
//! - files are written as `<name>.partial`, hash-verified, then renamed (never over an existing file);
//! - FAT32/exFAT-less targets: files of 4 GiB or more are refused up front;
//! - a path registry ("grants") so commands only act on paths the user picked in a dialog or
//!   that came from a scan/extraction, not on arbitrary strings from the page.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use sha1::{Digest, Sha1};

pub const PARTIAL: &str = ".partial";
pub const FAT_MAX: u64 = 0xFFFF_FFFF; // FAT32 max file size is 4 GiB - 1

/// Windows `canonicalize` returns `\\?\C:\...` or `\\?\UNC\...`; use the plain form.
pub fn simplify(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if rest.as_bytes().get(1) == Some(&b':') {
            return PathBuf::from(rest.to_string());
        }
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case("UNC\\") {
            return PathBuf::from(format!(r"\\{}", &rest[4..]));
        }
    }
    p
}

/// True for symlinks and, on Windows, any reparse point (junctions, mount points).
pub fn is_link(m: &fs::Metadata) -> bool {
    if m.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

/// Create (or walk) `root/rel` one component at a time. Refuses links/junctions and anything
/// that isn't a directory, and checks the canonical result stays under the canonical root.
pub fn ensure_dir_under(root: &Path, rel: &Path) -> Result<PathBuf, String> {
    let rm =
        fs::symlink_metadata(root).map_err(|e| format!("Cannot open {}: {e}", root.display()))?;
    if !rm.is_dir() && !rm.file_type().is_symlink() {
        return Err(format!("{} is not a folder.", root.display()));
    }
    let croot =
        fs::canonicalize(root).map_err(|e| format!("Cannot open {}: {e}", root.display()))?;
    let mut cur = croot.clone();
    for c in rel.components() {
        let Component::Normal(name) = c else {
            return Err(format!("Unsafe path component in {}", rel.display()));
        };
        cur.push(name);
        match fs::symlink_metadata(&cur) {
            Ok(m) if is_link(&m) => {
                return Err(format!(
                    "{} is a link or junction; not writing through it.",
                    cur.display()
                ))
            }
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("{} exists and is not a folder.", cur.display())),
            Err(_) => match fs::create_dir(&cur) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let m = fs::symlink_metadata(&cur).map_err(|e| e.to_string())?;
                    if is_link(&m) || !m.is_dir() {
                        return Err(format!("{} changed while copying; stopped.", cur.display()));
                    }
                }
                Err(e) => return Err(format!("Cannot create {}: {e}", cur.display())),
            },
        }
    }
    let canon = fs::canonicalize(&cur).map_err(|e| e.to_string())?;
    if !canon.starts_with(&croot) {
        return Err(format!(
            "{} resolves outside {}; stopped.",
            cur.display(),
            croot.display()
        ));
    }
    Ok(simplify(canon))
}

/// `copy_file_safe_with` for callers that don't cancel inside a file.
pub fn copy_file_safe(
    src: &Path,
    root: &Path,
    rel: &Path,
    progress: &mut dyn FnMut(u64),
) -> Result<bool, String> {
    copy_file_safe_with(src, root, rel, progress, &|| false)
}

/// Do two files hold the same bytes? The length is compared first, so files of different sizes cost
/// nothing. A read error is an error, not "different".
pub fn same_file_content(a: &Path, b: &Path, cancelled: &dyn Fn() -> bool) -> Result<bool, String> {
    let open = |p: &Path| File::open(p).map_err(|e| format!("Cannot read {}: {e}", p.display()));
    let (mut fa, mut fb) = (open(a)?, open(b)?);
    let len = |f: &File, p: &Path| f.metadata().map(|m| m.len()).map_err(|e| format!("Cannot read {}: {e}", p.display()));
    let mut left = len(&fa, a)?;
    if left != len(&fb, b)? {
        return Ok(false);
    }
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    while left > 0 {
        if cancelled() {
            return Err(crate::archive::ERR_CANCELLED.into());
        }
        let n = left.min(ba.len() as u64) as usize;
        fa.read_exact(&mut ba[..n]).map_err(|e| format!("Cannot read {}: {e}", a.display()))?;
        fb.read_exact(&mut bb[..n]).map_err(|e| format!("Cannot read {}: {e}", b.display()))?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
        left -= n as u64;
    }
    Ok(true)
}

/// Copy `src` to `root/rel` safely. Returns Ok(false) if an identical file is already there.
/// Errors (without touching it) if a different file is there. The source is hashed while it is
/// copied and the finished copy is read back and compared before it gets its real name.
/// `cancelled` is asked several times a second; a cancelled copy leaves nothing behind.
pub fn copy_file_safe_with(
    src: &Path,
    root: &Path,
    rel: &Path,
    progress: &mut dyn FnMut(u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, String> {
    let name = rel.file_name().ok_or("bad file name")?.to_owned();
    let dir = ensure_dir_under(root, rel.parent().unwrap_or(Path::new("")))?;
    let dest = dir.join(&name);
    match fs::symlink_metadata(&dest) {
        Ok(m) if is_link(&m) => {
            return Err(format!("{} is a link; not touching it.", dest.display()))
        }
        Ok(m) if m.is_file() && same_file_content(src, &dest, cancelled)? => return Ok(false),
        Ok(_) => {
            return Err(format!(
                "{} already exists with different content. Nothing was overwritten.",
                dest.display()
            ))
        }
        Err(_) => {}
    }
    let mut pname = name.clone();
    pname.push(PARTIAL);
    let partial = dir.join(pname);
    // A stale .partial (earlier unplug/crash) is ours to replace, but only if it's a plain file.
    if let Ok(m) = fs::symlink_metadata(&partial) {
        if is_link(&m) || !m.is_file() {
            return Err(format!(
                "{} is not a regular file; not touching it.",
                partial.display()
            ));
        }
        fs::remove_file(&partial)
            .map_err(|e| format!("Cannot clear stale {}: {e}", partial.display()))?;
    }
    let res = (|| -> Result<(), String> {
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
            .map_err(|e| format!("Cannot create {}: {e}", partial.display()))?;
        let mut f = File::open(src).map_err(|e| format!("Cannot read {}: {e}", src.display()))?;
        let src_len = f.metadata().map_err(|e| e.to_string())?.len();
        let mut buf = vec![0u8; 1 << 20];
        let mut hash = Sha1::new();
        let mut copied = 0u64;
        loop {
            if cancelled() {
                return Err(crate::archive::ERR_CANCELLED.into());
            }
            let k = f.read(&mut buf).map_err(|e| format!("Read failed: {e}"))?;
            if k == 0 {
                break;
            }
            hash.update(&buf[..k]);
            copied += k as u64;
            out.write_all(&buf[..k])
                .map_err(|e| format!("Write failed: {e}"))?;
            progress(k as u64);
        }
        out.sync_all().map_err(|e| format!("Write failed: {e}"))?;
        drop(out);
        if copied != src_len {
            return Err(format!("{} changed while it was being copied.", src.display()));
        }
        let mut back = File::open(&partial).map_err(|e| e.to_string())?;
        let mut check = Sha1::new();
        let mut n = 0u64;
        loop {
            if cancelled() {
                return Err(crate::archive::ERR_CANCELLED.into());
            }
            let k = back.read(&mut buf).map_err(|e| format!("Couldn't read the copy back: {e}"))?;
            if k == 0 {
                break;
            }
            check.update(&buf[..k]);
            n += k as u64;
        }
        drop(back);
        if check.finalize() != hash.finalize() || n != copied {
            return Err(format!(
                "Copy check failed for {} (the copy doesn't match the original).",
                dest.display()
            ));
        }
        // never rename over something that appeared meanwhile
        if fs::symlink_metadata(&dest).is_ok() {
            return Err(format!(
                "{} appeared while copying; nothing was overwritten.",
                dest.display()
            ));
        }
        fs::rename(&partial, &dest).map_err(|e| format!("Cannot finish {}: {e}", dest.display()))
    })();
    if res.is_err() {
        let _ = fs::remove_file(&partial);
    }
    res.map(|_| true)
}

/// Filesystem type name of the volume holding `p` ("FAT32", "exFAT", "NTFS", "vfat", "msdos"...).
#[cfg(windows)]
pub fn fs_type(p: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetVolumePathNameW(file: *const u16, out: *mut u16, len: u32) -> i32;
        fn GetVolumeInformationW(
            root: *const u16,
            name: *mut u16,
            nlen: u32,
            serial: *mut u32,
            maxc: *mut u32,
            flags: *mut u32,
            fs: *mut u16,
            fslen: u32,
        ) -> i32;
    }
    let w: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = [0u16; 512];
    let mut fsn = [0u16; 64];
    // SAFETY: NUL-terminated input, sized output buffers.
    unsafe {
        if GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), 512) == 0 {
            return None;
        }
        if GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fsn.as_mut_ptr(),
            64,
        ) == 0
        {
            return None;
        }
    }
    let n = fsn.iter().position(|&c| c == 0).unwrap_or(0);
    Some(String::from_utf16_lossy(&fsn[..n]))
}
#[cfg(not(windows))]
pub fn fs_type(p: &Path) -> Option<String> {
    let o = std::process::Command::new("stat")
        .args(["-f", "-c", "%T"])
        .arg(p)
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

pub fn is_fat(t: &str) -> bool {
    let t = t.to_ascii_lowercase();
    t == "fat32" || t == "fat" || t == "fat16" || t == "vfat" || t == "msdos"
}

const FAT32_HINT: &str = "The destination is a FAT32 drive, which cannot hold a file over 4 GB. Pick an NTFS or exFAT folder, or convert to Games on Demand (GOD) instead.";

/// Does this error say a file was too large for the file system (EFBIG / ERROR_FILE_TOO_LARGE)?
pub fn looks_file_too_large(err: &str) -> bool {
    let l = err.to_ascii_lowercase();
    l.contains("file too large")
        || l.contains("efbig")
        || l.contains("os error 27)")
        || l.contains("os error 223)")
        || l.contains("file size exceeds")
        || l.contains("too large for the destination")
}

/// Add the FAT32 explanation to a failed write, but only when the FAT32 4 GB limit is the likely
/// cause (R15 L4): the error says "file too large", or the job had a file of 4 GiB or more.
/// Error codes the page matches on (`CANCELLED`, `PASSWORD_REQUIRED`, ...) are left exactly as they are.
pub fn fat32_hint_text(err: String, dest_is_fat: bool, has_big_file: bool) -> String {
    let is_code = !err.is_empty()
        && err
            .chars()
            .all(|c| c.is_ascii_uppercase() || c == '_' || c == ':' || c.is_ascii_digit());
    let cause = looks_file_too_large(&err) || has_big_file;
    if dest_is_fat
        && cause
        && !is_code
        && !err.starts_with("SLOT_OCCUPIED")
        && !err.contains("FAT32")
    {
        format!("{err} {FAT32_HINT}")
    } else {
        err
    }
}

/// `fat32_hint_text` for a destination folder on disk. `big_file` is only asked on a FAT drive
/// when the error itself doesn't say "too large" (e.g. it lists the archive).
pub fn with_fat32_hint(err: String, dest: &Path, big_file: impl FnOnce() -> bool) -> String {
    let fat = fs_type(dest).map(|t| is_fat(&t)).unwrap_or(false);
    let big = fat && !looks_file_too_large(&err) && big_file();
    fat32_hint_text(err, fat, big)
}

/// Refuse up front if the target is FAT and any file is 4 GiB or larger.
pub fn fat_check(target: &Path, sizes: impl Iterator<Item = (PathBuf, u64)>) -> Result<(), String> {
    fat_check_type(fs_type(target).as_deref(), sizes)
}
pub fn fat_check_type(
    t: Option<&str>,
    sizes: impl Iterator<Item = (PathBuf, u64)>,
) -> Result<(), String> {
    let Some(t) = t else { return Ok(()) };
    if !is_fat(t) {
        return Ok(());
    }
    for (p, n) in sizes {
        if n > FAT_MAX {
            return Err(format!("{} is {:.1} GB, but the target drive is {t}, which can't hold files of 4 GB or more. Nothing was copied. Use an NTFS/exFAT drive (GOD games are already split into small parts).", p.display(), n as f64 / 1e9));
        }
    }
    Ok(())
}

// ---- Grants: paths the user picked or that came from a scan/extraction ----

#[derive(Default)]
pub struct Grants {
    /// Paths the user picked (or approved from a drive scan). Persisted.
    persist: Mutex<HashSet<PathBuf>>,
    /// Folders Unpack created this session (extraction claim_dir). Not persisted.
    session: Mutex<HashSet<PathBuf>>,
    file: Mutex<Option<PathBuf>>,
}

impl Grants {
    /// Persist grants in `file` (the app's own data folder), loading what's there.
    pub fn with_file(file: PathBuf) -> Self {
        let g = Grants::default();
        if let Ok(s) = fs::read_to_string(&file) {
            match serde_json::from_str::<Vec<PathBuf>>(&s) {
                Ok(v) => g.persist.lock().unwrap().extend(v.into_iter().take(5000)),
                Err(_) => {
                    static CORRUPT_BAK: AtomicU64 = AtomicU64::new(0);
                    let first = file.with_extension("json.bak");
                    let bak = if first.exists() {
                        let ts = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis())
                            .unwrap_or(0);
                        let n = CORRUPT_BAK.fetch_add(1, Ordering::SeqCst);
                        file.with_file_name(format!("grants.corrupt-{ts}-{n}.json.bak"))
                    } else {
                        first
                    };
                    let _ = fs::copy(&file, &bak);
                }
            }
        }
        *g.file.lock().unwrap() = Some(file);
        g
    }
    fn save(&self) {
        let s = self.persist.lock().unwrap();
        if let Some(f) = self.file.lock().unwrap().as_ref() {
            let v: Vec<&PathBuf> = s.iter().collect();
            let body = serde_json::to_string(&v).unwrap_or_default();
            if let Some(d) = f.parent() {
                let _ = fs::create_dir_all(d);
            }
            static N: AtomicU64 = AtomicU64::new(0);
            let tmp = f.with_file_name(format!(
                ".grants.{}.{:?}.{}.tmp",
                std::process::id(),
                std::thread::current().id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            if fs::write(&tmp, &body).is_ok() && fs::rename(&tmp, f).is_ok() {
                return;
            }
            let _ = fs::remove_file(&tmp);
        }
    }
    /// True when `p` canonicalizes to a granted path or is inside one.
    pub fn is_granted(&self, p: &str) -> bool {
        if p.trim().is_empty() {
            return false;
        }
        let Ok(c) = fs::canonicalize(p) else {
            return false;
        };
        self.allowed(&simplify(c))
    }
    /// Drop every persisted grant (used before rebuilding from `picked-folders.json`).
    pub fn clear_persist(&self) {
        self.persist.lock().unwrap().clear();
        self.save();
    }

    /// User-picked / scan-approved path — persisted across restarts.
    pub fn grant(&self, p: &Path) {
        let Ok(c) = fs::canonicalize(p) else { return };
        if self.persist.lock().unwrap().insert(simplify(c)) {
            self.save();
        }
    }
    /// Folder Unpack created this run (claim_dir). Session-only; never written to disk.
    pub fn grant_session(&self, p: &Path) {
        let Ok(c) = fs::canonicalize(p) else { return };
        self.session.lock().unwrap().insert(simplify(c));
    }
    fn allowed(&self, c: &Path) -> bool {
        self.persist
            .lock()
            .unwrap()
            .iter()
            .any(|g| c.starts_with(g))
            || self
                .session
                .lock()
                .unwrap()
                .iter()
                .any(|g| c.starts_with(g))
    }
    /// The canonical path if `p` is a granted path or inside one.
    pub fn check(&self, p: &str) -> Result<PathBuf, String> {
        let c =
            simplify(fs::canonicalize(p).map_err(|e| format!("Cannot open {}: {e}", plain(p)))?);
        if self.allowed(&c) {
            Ok(c)
        } else {
            Err(format!(
                "{} wasn't picked in Unpack. Pick it again with the button.",
                plain(p)
            ))
        }
    }
    /// Destination of an extraction: a granted folder, or ("Extract beside") the folder that holds
    /// one of `sources`, which must already be checked paths. Picking a single file in the dialog
    /// grants that file only, not its folder.
    pub fn check_dest_beside(&self, dest: &str, sources: &[PathBuf]) -> Result<PathBuf, String> {
        self.check(dest).or_else(|e| {
            let Ok(d) = fs::canonicalize(dest).map(simplify) else {
                return Err(e);
            };
            let beside = sources.iter().filter_map(|s| s.parent()).any(|p| {
                fs::canonicalize(p).map(simplify).is_ok_and(|p| p == d)
            });
            if beside {
                Ok(d)
            } else {
                Err(e)
            }
        })
    }
    /// Like check, but also accepts a path that does not exist yet whose parent *is* granted
    /// (e.g. create_archive outFile, download destination file).
    pub fn check_or_parent(&self, p: &str) -> Result<PathBuf, String> {
        match self.check(p) {
            Ok(c) => Ok(c),
            Err(_) => {
                let pb = PathBuf::from(p);
                let parent = pb
                    .parent()
                    .ok_or_else(|| format!("{} wasn't picked in Unpack.", plain(p)))?;
                let _ = self.check(&parent.display().to_string())?;
                Ok(simplify(pb))
            }
        }
    }
}

/// Strip the Windows `\\?\` prefix from strings shown to the user.
pub fn plain(s: &str) -> String {
    simplify(PathBuf::from(s)).display().to_string()
}

/// Write a small text export (settings, mod names, links) to a path the user picked in a
/// Save dialog. Refuses folders, oversized bodies and paths outside the granted folder.
pub fn write_export_text(grants: &Grants, path: &str, text: &str) -> Result<String, String> {
    if text.len() > 16 << 20 {
        return Err("Export is too large (over 16 MB).".into());
    }
    let p = grants.check_or_parent(path)?;
    if p.is_dir() {
        return Err(format!("{} is a folder. Pick a file name.", plain(path)));
    }
    // R21 M1: a fresh random temp name opened with create_new (O_CREAT|O_EXCL: never follows
    // or reuses an existing file or symlink), then an atomic rename onto the picked name.
    let dir = p.parent().ok_or_else(|| format!("Couldn't save {}.", plain(path)))?;
    let base = p.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    let (tmp, mut f) = {
        let mut tries = 0;
        loop {
            let mut r = [0u8; 8];
            getrandom::getrandom(&mut r).map_err(|e| format!("Couldn't save {}: {e}", plain(path)))?;
            let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
            let t = dir.join(format!(".{base}.unpack-tmp-{hex}"));
            match fs::OpenOptions::new().write(true).create_new(true).open(&t) {
                Ok(f) => break (t, f),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 8 => tries += 1,
                Err(e) => return Err(format!("Couldn't save {}: {e}", plain(path))),
            }
        }
    };
    let w = f.write_all(text.as_bytes()).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = w {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Couldn't save {}: {e}", plain(path)));
    }
    fs::rename(&tmp, &p).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Couldn't save {}: {e}", plain(path))
    })?;
    Ok(p.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn beside_dest_needs_a_source_in_that_folder() {
        let d = tmp("beside");
        let (here, other) = (d.join("here"), d.join("other"));
        fs::create_dir_all(&here).unwrap();
        fs::create_dir_all(&other).unwrap();
        let arch = here.join("a.7z");
        fs::write(&arch, b"x").unwrap();
        let g = Grants::default();
        g.grant(&arch);
        assert!(g.check(here.to_str().unwrap()).is_err());
        let src = [g.check(arch.to_str().unwrap()).unwrap()];
        assert_eq!(
            g.check_dest_beside(here.to_str().unwrap(), &src).unwrap(),
            fs::canonicalize(&here).unwrap()
        );
        assert!(g.check_dest_beside(other.to_str().unwrap(), &src).is_err());
        assert!(g.check_dest_beside(d.to_str().unwrap(), &src).is_err());
        assert!(g.check_dest_beside(here.to_str().unwrap(), &[]).is_err());
    }
    #[test]
    fn simplify_strips_extended_unc_prefix() {
        let p = PathBuf::from(r"\\?\UNC\server\share\games");
        assert_eq!(
            simplify(p).to_string_lossy().replace('/', "\\"),
            r"\\server\share\games"
        );
    }
    fn tmp(n: &str) -> crate::testutil::TmpDir {
        crate::testutil::TmpDir::canonical(&format!("safe-{n}"))
    }
    #[cfg(unix)]
    #[test]
    fn r5_refuses_symlinked_components() {
        let d = tmp("link");
        let (usb, else_) = (d.join("usb"), d.join("elsewhere"));
        fs::create_dir_all(&usb).unwrap();
        fs::create_dir_all(&else_).unwrap();
        std::os::unix::fs::symlink(&else_, usb.join("Content")).unwrap();
        fs::write(d.join("f"), b"x").unwrap();
        assert!(copy_file_safe(
            &d.join("f"),
            &usb,
            Path::new("Content/0000000000000000/f"),
            &mut |_| {}
        )
        .unwrap_err()
        .contains("link"));
        assert!(
            fs::read_dir(&else_).unwrap().next().is_none(),
            "nothing written outside the USB"
        );
        assert!(ensure_dir_under(&usb, Path::new("../x")).is_err());
        fs::remove_dir_all(&d).unwrap();
    }
    #[test]
    fn cancelled_copy_leaves_nothing_and_compare_sees_length_and_content() {
        let d = tmp("cancel");
        let usb = d.join("usb");
        fs::create_dir_all(&usb).unwrap();
        let src = d.join("big");
        fs::write(&src, vec![3u8; 5 << 20]).unwrap();
        // cancel while writing, then while the finished copy is read back
        for stop_after in [2u64 << 20, 5 << 20] {
            let done = std::cell::Cell::new(0u64);
            let e = copy_file_safe_with(&src, &usb, Path::new("big"), &mut |k| done.set(done.get() + k), &|| done.get() >= stop_after).unwrap_err();
            assert_eq!(e, crate::archive::ERR_CANCELLED);
            assert_eq!(fs::read_dir(&usb).unwrap().count(), 0);
        }
        assert!(copy_file_safe(&src, &usb, Path::new("big"), &mut |_| {}).unwrap());
        assert!(same_file_content(&src, &usb.join("big"), &|| false).unwrap());
        let mut b = fs::read(&src).unwrap();
        *b.last_mut().unwrap() = 4;
        fs::write(d.join("other"), &b).unwrap();
        assert!(!same_file_content(&src, &d.join("other"), &|| false).unwrap());
        b.pop();
        fs::write(d.join("other"), &b).unwrap();
        assert!(!same_file_content(&src, &d.join("other"), &|| false).unwrap());
    }
    #[test]
    fn r5_partial_then_rename_and_stale_partial_cleared() {
        let d = tmp("part");
        let usb = d.join("usb");
        fs::create_dir_all(usb.join("Plugins")).unwrap();
        fs::write(d.join("menu.xex"), vec![7u8; 300_000]).unwrap();
        fs::write(usb.join("Plugins/menu.xex.partial"), b"half").unwrap(); // left by an unplug
        assert!(copy_file_safe(
            &d.join("menu.xex"),
            &usb,
            Path::new("Plugins/menu.xex"),
            &mut |_| {}
        )
        .unwrap());
        assert_eq!(
            fs::read(usb.join("Plugins/menu.xex")).unwrap().len(),
            300_000
        );
        assert!(!usb.join("Plugins/menu.xex.partial").exists());
        assert!(
            !copy_file_safe(
                &d.join("menu.xex"),
                &usb,
                Path::new("Plugins/menu.xex"),
                &mut |_| {}
            )
            .unwrap(),
            "identical skipped"
        );
        fs::write(usb.join("Plugins/menu.xex"), b"OTHER").unwrap();
        assert!(copy_file_safe(
            &d.join("menu.xex"),
            &usb,
            Path::new("Plugins/menu.xex"),
            &mut |_| {}
        )
        .is_err());
        assert_eq!(fs::read(usb.join("Plugins/menu.xex")).unwrap(), b"OTHER");
        fs::remove_dir_all(&d).unwrap();
    }
    #[test]
    fn r5_fat_limit() {
        assert!(
            is_fat("FAT32")
                && is_fat("vfat")
                && is_fat("msdos")
                && !is_fat("exFAT")
                && !is_fat("NTFS")
        );
        let hinted = fat32_hint_text("7-Zip failed on big.iso".into(), true, true);
        assert!(
            hinted.starts_with("7-Zip failed on big.iso")
                && hinted.contains("FAT32")
                && hinted.contains("4 GB"),
            "{hinted}"
        );
        assert_eq!(
            fat32_hint_text("7-Zip failed".into(), false, true),
            "7-Zip failed"
        );
        for code in [
            "CANCELLED",
            "PASSWORD_REQUIRED",
            "WRONG_PASSWORD",
            "SLOT_OCCUPIED:2:x",
        ] {
            assert_eq!(
                fat32_hint_text(code.into(), true, true),
                code,
                "codes the page matches on are never decorated"
            );
        }
        assert_eq!(
            fat32_hint_text(hinted.clone(), true, true),
            hinted,
            "no double hint"
        );
        // R15 L4: unrelated failures on a FAT drive get no hint
        for e in [
            "The archive is damaged (CRC failed).",
            "There is not enough space on the disk.",
            "Cannot write to E:\\x: path not found",
        ] {
            assert_eq!(fat32_hint_text(e.into(), true, false), e);
        }
        assert!(fat32_hint_text(
            "Write failed: File too large (os error 27)".into(),
            true,
            false
        )
        .contains("FAT32"));
        assert!(
            fat32_hint_text("Could not write: (os error 223)".into(), true, false)
                .contains("FAT32")
        );
        let big = || {
            vec![
                (PathBuf::from("a"), 10),
                (PathBuf::from("game.iso"), 5_000_000_000u64),
            ]
            .into_iter()
        };
        assert!(fat_check_type(Some("FAT32"), big())
            .unwrap_err()
            .contains("4 GB"));
        assert!(fat_check_type(Some("NTFS"), big()).is_ok());
        assert!(fat_check_type(
            Some("vfat"),
            vec![(PathBuf::from("x"), FAT_MAX)].into_iter()
        )
        .is_ok());
        assert!(fs_type(&std::env::temp_dir()).is_some());
    }
    #[test]
    fn r5_grants() {
        let d = tmp("grant");
        fs::create_dir_all(d.join("lib/game")).unwrap();
        fs::create_dir_all(d.join("other")).unwrap();
        let g = Grants::with_file(d.join("state/grants.json"));
        g.grant(&d.join("lib"));
        assert!(g.check(d.join("lib/game").to_str().unwrap()).is_ok());
        assert!(
            g.check(d.join("lib/../other").to_str().unwrap()).is_err(),
            "../ escape refused"
        );
        assert!(g.check(d.join("other").to_str().unwrap()).is_err());
        let g2 = Grants::with_file(d.join("state/grants.json"));
        assert!(
            g2.check(d.join("lib/game").to_str().unwrap()).is_ok(),
            "persisted"
        );
        // session grants are not persisted
        fs::create_dir_all(d.join("newclaim")).unwrap();
        g.grant_session(&d.join("newclaim"));
        assert!(g.check(d.join("newclaim").to_str().unwrap()).is_ok());
        let g3 = Grants::with_file(d.join("state/grants.json"));
        assert!(
            g3.check(d.join("newclaim").to_str().unwrap()).is_err(),
            "session not on disk"
        );
        assert!(g3.check(d.join("lib/game").to_str().unwrap()).is_ok());
        fs::remove_dir_all(&d).unwrap();
    }
    #[test]
    fn r5_addendum_skip_does_not_grant_existing() {
        // Mirrors Overseer: claiming an existing folder name with Skip must not grant it.
        // (The real extract path is tested via created:false; here we assert grant_session is opt-in.)
        let d = tmp("skipgrant");
        fs::create_dir_all(d.join("secret")).unwrap();
        fs::write(d.join("secret/notes.txt"), b"x").unwrap();
        let g = Grants::default();
        // without grant_session, secret isn't usable
        assert!(g
            .check(d.join("secret/notes.txt").to_str().unwrap())
            .is_err());
        g.grant(&d); // parent picked
        assert!(
            g.check(d.join("secret/notes.txt").to_str().unwrap())
                .is_ok(),
            "under picked parent"
        );
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn grants_save_atomic_and_corrupt_load() {
        let d = tmp("grants-io");
        let f = d.join("state/grants.json");
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, b"not json").unwrap();
        let g = Grants::with_file(f.clone());
        assert!(g.persist.lock().unwrap().is_empty());
        assert!(f.with_extension("json.bak").is_file());
        fs::create_dir_all(d.join("lib/game")).unwrap();
        g.grant(&d.join("lib"));
        assert!(g.check(d.join("lib/game").to_str().unwrap()).is_ok());
        let g2 = Grants::with_file(f.clone());
        assert!(g2.check(d.join("lib/game").to_str().unwrap()).is_ok());
        let stray: Vec<_> = fs::read_dir(d.join("state"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().contains(".tmp"))
            .collect();
        assert!(stray.is_empty(), "{stray:?}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn grants_corrupt_backup_not_overwritten() {
        let d = tmp("grants-bak");
        let f = d.join("state/grants.json");
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, b"not json").unwrap();
        let _ = Grants::with_file(f.clone());
        let bak1 = f.with_extension("json.bak");
        assert!(bak1.is_file());
        fs::write(&f, b"{bad again}").unwrap();
        let _ = Grants::with_file(f.clone());
        assert!(bak1.is_file());
        let extra = fs::read_dir(d.join("state"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("grants.corrupt-"))
            .count();
        assert_eq!(extra, 1);
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn r21_m1_export_temp_never_follows_symlink_or_clobbers() {
        let d = tmp("m1");
        let g = Grants::default();
        g.grant(d.path());
        let victim = d.path().join("victim");
        fs::write(&victim, b"VICTIM").unwrap();
        let gd = d.path().join("g");
        fs::create_dir(&gd).unwrap();
        g.grant(&gd);
        std::os::unix::fs::symlink(&victim, gd.join("out.unpack-tmp")).unwrap();
        let out = gd.join("out.json");
        write_export_text(&g, &out.display().to_string(), "EXPORT").unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"VICTIM");
        assert!(!fs::symlink_metadata(&out).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&out).unwrap(), b"EXPORT");
        // a user file with the old temp name is left alone too
        let user = gd.join("b.unpack-tmp");
        fs::write(&user, b"MINE").unwrap();
        write_export_text(&g, &gd.join("b.json").display().to_string(), "X").unwrap();
        assert_eq!(fs::read(&user).unwrap(), b"MINE");
        // no temp files left behind
        assert!(fs::read_dir(&gd).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".unpack-tmp-")));
    }
}
