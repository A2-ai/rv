use fs_err as fs;
use std::fs::Metadata;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use tar::Archive;
use walkdir::WalkDir;

use crate::consts::{CONFIG_FILENAME, LOCKFILE_NAME, RV_DIR_NAME};

/// The files/folders rv itself writes in a project.
const RV_PROJECT_FILES: [&str; 3] = [RV_DIR_NAME, LOCKFILE_NAME, CONFIG_FILENAME];

fn is_rv_project_dir(path: &Path) -> bool {
    path.join(CONFIG_FILENAME).exists() || path.join(LOCKFILE_NAME).exists()
}

#[cfg(feature = "cli")]
use rayon::prelude::*;

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    let resolved = link
        .parent()
        .map(|p| p.join(target))
        .unwrap_or_else(|| target.to_path_buf());
    if resolved.is_dir() {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

/// Copies the mtime of a file onto its copy.
/// It can fail on Windows because it requires write which can have issues with some files
/// but let it continue either way
pub(crate) fn preserve_mtime(destination: &Path, mtime: std::io::Result<SystemTime>) {
    let res = mtime.and_then(|mtime| {
        std::fs::set_times(destination, std::fs::FileTimes::new().set_modified(mtime))
    });
    if let Err(e) = res {
        log::debug!(
            "Could not preserve mtime for {}: {e}",
            destination.display()
        );
    }
}

/// Copy the whole content of a folder to another folder
pub(crate) fn copy_folder(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Result<(), std::io::Error> {
    let from = from.as_ref();
    let to = to.as_ref();

    for entry in WalkDir::new(from) {
        let entry = entry?;
        let path = entry.path();

        let relative = path.strip_prefix(from).expect("walkdir starts with root");
        let out_path = to.join(relative);

        let file_type = entry.file_type();
        if file_type.is_symlink() {
            let target = fs::read_link(path)?;
            symlink(&target, &out_path)?;
        } else if file_type.is_dir() {
            fs::create_dir_all(&out_path)?;
        } else {
            fs::copy(path, &out_path)?;
            preserve_mtime(&out_path, entry.metadata()?.modified());
        }
    }

    Ok(())
}

/// Copy the whole content of a folder to another folder using parallel processing
/// This is optimized for NFS scenarios where parallel I/O can improve performance
/// Thread count can be configured via the RV_COPY_THREADS environment variable
#[cfg(feature = "cli")]
fn copy_folder_parallel(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    default_num_threads: usize,
) -> Result<(), std::io::Error> {
    use crate::consts::COPY_THREADS_ENV_VAR_NAME;

    let num_threads = std::env::var(COPY_THREADS_ENV_VAR_NAME)
        .ok()
        .and_then(|x| x.parse::<usize>().ok())
        .unwrap_or(default_num_threads);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(num_threads)
        .build()
        .map_err(std::io::Error::other)?;

    let from = from.as_ref();
    let to = to.as_ref();

    // Collect all entries and copy them in parallel
    let entries: Result<Vec<_>, _> = WalkDir::new(from)
        .into_iter()
        .collect::<Result<Vec<_>, _>>();
    let entries = entries?;

    pool.install(|| {
        entries.par_iter().try_for_each(|entry| {
            let path = entry.path();
            let relative = path.strip_prefix(from).expect("walkdir starts with root");
            let out_path = to.join(relative);

            let file_type = entry.file_type();
            if file_type.is_symlink() {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let target = fs::read_link(path)?;
                symlink(&target, &out_path)?;
            } else if file_type.is_dir() {
                fs::create_dir_all(&out_path)?;
            } else {
                // Ensure parent directory exists before copying file
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(path, &out_path)?;
                preserve_mtime(&out_path, entry.metadata()?.modified());
            }
            Ok::<(), std::io::Error>(())
        })
    })?;

    Ok(())
}

fn metadata(path: impl AsRef<Path>) -> Result<Metadata, std::io::Error> {
    let path = path.as_ref();
    fs::metadata(path)
}

/// Returns the maximum mtime found in the given folder, looking at all subfolders and
/// following symlinks
/// Taken from cargo crates/cargo-util/src/paths.rs
/// We keep it simple for now and just mtime even if it causes more rebuilds than mtime + hashes
///
/// Everything rv writes in a project (lockfile, config, library) is skipped.
/// See https://github.com/A2-ai/rv/issues/525
pub(crate) fn mtime_recursive(folder: impl AsRef<Path>) -> Result<i64, std::io::Error> {
    let meta = metadata(folder.as_ref())?;
    let root_mtime = meta.modified()?;
    if !meta.is_dir() {
        return Ok(unix_seconds(root_mtime));
    }

    // TODO: filter out hidden files/folders?
    let max_mtime = WalkDir::new(folder)
        .follow_links(true)
        .into_iter()
        .filter_entry(|e| {
            // Always allow root folder
            e.depth() == 0
                || !e
                    .file_name()
                    .to_str()
                    .is_some_and(|n| RV_PROJECT_FILES.contains(&n))
        })
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            if e.file_type().is_dir() && is_rv_project_dir(e.path()) {
                return None;
            }
            if e.path_is_symlink() {
                // Use the mtime of both the symlink and its target, to
                // handle the case where the symlink is modified to a
                // different target.
                let sym_meta = match fs::symlink_metadata(e.path()) {
                    Ok(m) => m,
                    Err(err) => {
                        log::debug!(
                            "failed to determine mtime while fetching symlink metadata of {}: {}",
                            e.path().display(),
                            err
                        );
                        return None;
                    }
                };
                let sym_mtime = sym_meta.modified().ok()?;
                // Walkdir follows symlinks.
                match e.metadata() {
                    Ok(target_meta) => Some(sym_mtime.max(target_meta.modified().ok()?)),
                    Err(err) => {
                        log::debug!(
                            "failed to determine mtime of symlink target for {}: {}",
                            e.path().display(),
                            err
                        );
                        Some(sym_mtime)
                    }
                }
            } else {
                let meta = match e.metadata() {
                    Ok(m) => m,
                    Err(err) => {
                        log::debug!(
                            "failed to determine mtime while fetching metadata of {}: {}",
                            e.path().display(),
                            err
                        );
                        return None;
                    }
                };
                meta.modified().ok()
            }
        })
        .max() // or_else handles the case where there are no files in the directory.
        .unwrap_or(root_mtime);
    Ok(unix_seconds(max_mtime))
}

fn unix_seconds(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Untars an archive in the given destination folder, returning a path to the first folder in what
/// was extracted since R tarballs are (always?) a folder
/// For windows binaries, they are in .zip archives and will be unzipped
pub(crate) fn untar_archive<R: Read>(
    mut reader: R,
    dest: impl AsRef<Path>,
    compute_hash: bool,
) -> Result<(Option<PathBuf>, Option<String>), std::io::Error> {
    let dest = dest.as_ref();
    fs::create_dir_all(dest)?;

    let mut hash = None;
    let mut buffer = Vec::new();
    reader.read_to_end(&mut buffer)?;
    if compute_hash {
        let mut hasher = Sha256::new();
        hasher.update(&buffer);
        hash = Some(hex::encode(hasher.finalize()));
    }

    match buffer[..4] {
        // zip
        [0x50, 0x4b, 0x03, 0x04] => {
            // zip lib requires Seek
            let cursor = std::io::Cursor::new(buffer);
            zip::read::ZipArchive::new(cursor)?.extract(dest)?;
        }
        // tar.gz, .tgz
        [0x1F, 0x8B, ..] => {
            // If we are on NFS on Linux and using the CLI, we will untar in /dev/shm and
            // then copy the package in parallel to the destination if there are more than `n` files.
            // For smaller packages, we keep doing a serial copy.
            // In all other cases we do a normal untar in destination
            let use_nfs_optimization =
                cfg!(feature = "cli") && Path::new("/dev/shm").exists() && is_network_fs(dest)?;
            let mut done = false;

            if use_nfs_optimization {
                log::debug!("Using NFS optimization for untarring archive");

                match tempfile::tempdir_in("/dev/shm") {
                    Ok(temp_dir) => {
                        let tar = GzDecoder::new(buffer.as_slice());
                        let mut archive = Archive::new(tar);
                        if archive.unpack(temp_dir.path()).is_ok() {
                            // Count files to determine if we should use parallel copy
                            let file_count = WalkDir::new(temp_dir.path())
                                .into_iter()
                                .filter_map(|e| e.ok())
                                .filter(|e| e.file_type().is_file())
                                .count();

                            // Magic number only used once, looks good though
                            if file_count < 50 {
                                log::debug!("Too few files ({file_count}), using sequential copy",);
                                copy_folder(temp_dir.path(), dest)?;
                            } else {
                                #[cfg(feature = "cli")]
                                {
                                    let default_num_threads = if file_count < 1000 {
                                        4
                                    } else if file_count < 5000 {
                                        8
                                    } else {
                                        // This might only be BH?
                                        16
                                    };
                                    log::debug!(
                                        "{file_count} files found, using parallel copy with a default of {default_num_threads} threads",
                                    );
                                    copy_folder_parallel(
                                        temp_dir.path(),
                                        dest,
                                        default_num_threads,
                                    )?;
                                }
                            }

                            done = true;
                        }
                    }
                    Err(err) => {
                        log::warn!(
                            "Failed to create temp dir in /dev/shm, falling back to direct extraction: {err}"
                        );
                    }
                }
            }

            if !done {
                // Direct extraction as fallback
                let tar = GzDecoder::new(buffer.as_slice());
                let mut archive = Archive::new(tar);
                archive.unpack(dest)?;
            }
        }
        _ => {
            return Err(std::io::Error::other("not tar.gz or a .zip archive"));
        }
    }

    let dir: Option<PathBuf> = fs::read_dir(dest)?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            if entry.file_type().ok()?.is_dir() {
                Some(entry.path())
            } else {
                None
            }
        })
        .next();

    Ok((dir, hash))
}

/// Lustre filesystem magic number from Linux kernel headers
/// Defined in fs/lustre/include/uapi/linux/lustre/lustre_user.h
/// FSx Lustre (AWS) uses this filesystem type
#[cfg(all(target_os = "linux", target_env = "musl"))]
const LUSTRE_SUPER_MAGIC: nix::sys::statfs::FsType =
    nix::sys::statfs::FsType(0x0BD00BD0 as libc::c_ulong);

#[cfg(all(target_os = "linux", not(target_env = "musl")))]
const LUSTRE_SUPER_MAGIC: nix::sys::statfs::FsType =
    nix::sys::statfs::FsType(0x0BD00BD0 as libc::__fsword_t);

/// Checks if the given path is on a network filesystem (NFS or Lustre)
/// This is used to adjust the link strategy and enable NFS-optimized copying
#[cfg(target_os = "linux")]
pub fn is_network_fs(path: impl AsRef<Path>) -> Result<bool, std::io::Error> {
    use nix::sys::statfs::{NFS_SUPER_MAGIC, statfs};
    let st = statfs(path.as_ref()).map_err(std::io::Error::other)?;

    let fs_type = st.filesystem_type();
    Ok(fs_type == NFS_SUPER_MAGIC || fs_type == LUSTRE_SUPER_MAGIC)
}

#[cfg(not(target_os = "linux"))]
pub fn is_network_fs(_path: impl AsRef<Path>) -> std::io::Result<bool> {
    Ok(false)
}

/// Turns a canonicalized path into the most compatible form, since R and the Rtools shell
/// can't handle the verbatim paths (`\\?\C:\...`) `canonicalize` returns on Windows.
/// A no-op on Unix, and on any path that has no prefix to remove.
pub(crate) fn simplify_path(path: &Path) -> PathBuf {
    let path = dunce::simplified(path);

    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\UNC\")) {
        Some(share) => PathBuf::from(format!(r"\\{share}")),
        None => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::LIBRARY_METADATA_FILENAME;

    // https://github.com/A2-ai/rv/issues/498
    #[test]
    fn can_simplify_unc_path() {
        let cases = [
            // `UNC\` replaces the leading `\\`
            (
                r"\\?\UNC\data\users\myproject\pkg.tar.gz",
                r"\\data\users\myproject\pkg.tar.gz",
            ),
            // Already usable, left alone
            (r"\\data\users\myproject", r"\\data\users\myproject"),
            ("/home/me/pkg.tar.gz", "/home/me/pkg.tar.gz"),
        ];

        for (input, expected) in cases {
            assert_eq!(
                simplify_path(Path::new(input)),
                PathBuf::from(expected),
                "input: {input}"
            );
        }
    }

    // https://github.com/A2-ai/rv/issues/525
    // A local package can point at the project itself (eg `path = "."` with a `directory`) and
    // everything rv writes there happens after we record the mtime of that package, so it would
    // look changed on every sync and be rebuilt forever.
    #[test]
    fn mtime_recursive_ignores_what_rv_writes_in_a_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("R").join("pkg")).unwrap();
        fs::write(root.join(CONFIG_FILENAME), "[project]").unwrap();
        fs::write(
            root.join("R").join("pkg").join("DESCRIPTION"),
            "Package: pkg",
        )
        .unwrap();

        let before = mtime_recursive(root).unwrap();
        let after_sync = before + 500;
        let after_sync_times = std::fs::FileTimes::new().set_modified(
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(after_sync as u64),
        );

        // What a sync writes: the library, the lockfile and, since both are new entries in it,
        // the mtime of the project folder itself
        let library = root.join(RV_DIR_NAME).join("library").join("pkg");
        fs::create_dir_all(&library).unwrap();
        fs::write(library.join(LIBRARY_METADATA_FILENAME), "{}").unwrap();
        fs::write(root.join(LOCKFILE_NAME), "").unwrap();
        for p in [
            root.to_path_buf(),
            root.join(RV_DIR_NAME),
            root.join(LOCKFILE_NAME),
            root.join(CONFIG_FILENAME),
            library.join(LIBRARY_METADATA_FILENAME),
        ] {
            std::fs::set_times(&p, after_sync_times).unwrap();
        }
        assert_eq!(mtime_recursive(root).unwrap(), before);

        // But the package sources still count
        std::fs::set_times(
            root.join("R").join("pkg").join("DESCRIPTION"),
            after_sync_times,
        )
        .unwrap();
        assert_eq!(mtime_recursive(root).unwrap(), after_sync);
    }

    fn zip_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    // Windows binary packages are .zip archives, unpacked by `untar_archive`.
    #[test]
    fn untar_archive_unpacks_a_zip() {
        let description: &[u8] = b"Package: pkg\nVersion: 1.0.0\n";
        let bytes = zip_with(&[
            ("pkg/DESCRIPTION", description),
            ("pkg/R/pkg", b"lazy-load database"),
        ]);
        let dest = tempfile::tempdir().unwrap();

        let (dir, hash) = untar_archive(bytes.as_slice(), dest.path(), true).unwrap();

        assert_eq!(dir, Some(dest.path().join("pkg")));
        assert_eq!(
            fs::read(dest.path().join("pkg").join("DESCRIPTION")).unwrap(),
            description
        );
        assert_eq!(
            fs::read(dest.path().join("pkg").join("R").join("pkg")).unwrap(),
            b"lazy-load database"
        );
        assert_eq!(hash, Some(hex::encode(Sha256::digest(&bytes))));
    }

    // A downloaded archive must not write outside the folder it is unpacked into.
    #[test]
    fn untar_archive_keeps_zip_entries_inside_dest() {
        let bytes = zip_with(&[("pkg/DESCRIPTION", b"Package: pkg\n"), ("../escaped", b"x")]);
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("dest");

        // Refusing the archive and unpacking it without the escaping entry are both fine.
        let _ = untar_archive(bytes.as_slice(), &dest, false);

        assert!(!root.path().join("escaped").exists());
    }
}
