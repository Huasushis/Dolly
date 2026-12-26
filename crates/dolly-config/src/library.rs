//! The directory of installed packages.
//!
//! Installing copies a package and records a digest of its contents. This is
//! the moment to decide whether to trust it: templates can only name installed
//! packages, never a program path.

use crate::manifest::{FILE_NAME, Manifest, Runtime};
use crate::template::release_order;
use crate::{ConfigError, Result, check_name, ensure, fail};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

const MAX_FILES: usize = 20_000;
const MAX_BYTES: u64 = 512 << 20;
/// Left out when a package is copied: generated on use, or version control.
const SKIPPED: &[&str] = &["__pycache__", ".git", ".DS_Store"];

#[derive(Debug, Clone, PartialEq)]
pub struct Installed {
    pub manifest: Manifest,
    pub digest: String,
    pub directory: PathBuf,
}

/// Installed packages by name and release.
#[derive(Debug, Clone, Default)]
pub struct Library {
    root: PathBuf,
    packages: BTreeMap<String, BTreeMap<((u32, u32, u32), String), Installed>>,
}

fn io<T>(path: &Path, result: std::io::Result<T>) -> Result<T> {
    result.map_err(|e| ConfigError(format!("{}: {e}", path.display())))
}

/// Reads and checks the manifest and the file set of a package directory.
pub fn inspect(directory: &Path) -> Result<Installed> {
    let manifest: Manifest = crate::read(&directory.join(FILE_NAME))?;
    let place =
        |e: ConfigError| ConfigError(format!("{}: {e}", directory.join(FILE_NAME).display()));
    manifest.validate().map_err(place)?;
    let files = list(directory)?;
    let entry = files.iter().find(|f| f.name == manifest.run.entry);
    let Some(entry) = entry else {
        return fail(format!("run.entry {:?} does not exist in the package", manifest.run.entry));
    };
    ensure(manifest.run.runtime != Runtime::Native || entry.executable, || {
        format!("run.entry {:?} is not executable", manifest.run.entry)
    })?;
    let digest = digest(directory, &files)?;
    Ok(Installed { manifest, digest, directory: directory.to_path_buf() })
}

struct File {
    /// Relative path with `/` separators.
    name: String,
    executable: bool,
    bytes: u64,
}

fn list(directory: &Path) -> Result<Vec<File>> {
    let mut found = Vec::new();
    let mut total = 0;
    let mut pending = vec![(directory.to_path_buf(), String::new())];
    while let Some((path, prefix)) = pending.pop() {
        for entry in io(&path, fs::read_dir(&path))? {
            let entry = io(&path, entry)?;
            let Ok(name) = entry.file_name().into_string() else {
                return fail(format!("{}: a file name is not UTF-8", path.display()));
            };
            if SKIPPED.contains(&name.as_str()) {
                continue;
            }
            let full = entry.path();
            let relative = format!("{prefix}{name}");
            let meta = io(&full, fs::symlink_metadata(&full))?;
            if meta.is_dir() {
                pending.push((full, format!("{relative}/")));
            } else if meta.is_file() {
                total += meta.len();
                let executable = meta.permissions().mode() & 0o100 != 0;
                found.push(File { name: relative, executable, bytes: meta.len() });
            } else {
                return fail(format!(
                    "{}: only files and directories can be packaged",
                    full.display()
                ));
            }
            ensure(found.len() <= MAX_FILES && total <= MAX_BYTES, || {
                format!("a package is limited to {MAX_FILES} files and {MAX_BYTES} bytes")
            })?;
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

fn digest(directory: &Path, files: &[File]) -> Result<String> {
    let mut all = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    for file in files {
        let path = directory.join(&file.name);
        let mut one = Sha256::new();
        let mut reader = io(&path, fs::File::open(&path))?;
        loop {
            let n = io(&path, reader.read(&mut buffer))?;
            if n == 0 {
                break;
            }
            one.update(&buffer[..n]);
        }
        all.update((file.name.len() as u64).to_be_bytes());
        all.update(file.name.as_bytes());
        all.update([file.executable as u8]);
        all.update(one.finalize());
    }
    Ok(all.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn private_directory(path: &Path) -> Result<()> {
    io(path, fs::DirBuilder::new().recursive(true).mode(0o700).create(path))
}

impl Library {
    /// Reads the manifests of all installed packages. File contents are
    /// checked by [`verify`](Self::verify) when a package is about to run.
    pub fn open(root: &Path) -> Result<Library> {
        let mut library = Library { root: root.to_path_buf(), packages: BTreeMap::new() };
        if !root.exists() {
            return Ok(library);
        }
        for name in subdirectories(root)? {
            for release in subdirectories(&root.join(&name))? {
                if release.starts_with(".new-") {
                    continue;
                }
                let place = root.join(&name).join(&release);
                let directory = place.join("files");
                let manifest: Manifest = crate::read(&directory.join(FILE_NAME))?;
                manifest.validate()?;
                let digest = io(&place, fs::read_to_string(place.join("digest")))?;
                let digest = digest.trim().to_string();
                ensure(manifest.name == name && manifest.release == release, || {
                    format!("{}: contains {} {}", place.display(), manifest.name, manifest.release)
                })?;
                library.add(Installed { manifest, digest, directory });
            }
        }
        Ok(library)
    }

    /// Where installed packages are. Empty for a library made by `in_place`.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Reads the directory again. A library made by `in_place` stays as it is.
    pub fn reopen(&self) -> Result<Library> {
        if self.root.as_os_str().is_empty() { Ok(self.clone()) } else { Library::open(&self.root) }
    }

    fn add(&mut self, package: Installed) {
        // Older libraries may contain two spellings of the same version.
        // Keep both addressable by their exact names.
        let release = (release_order(&package.manifest.release), package.manifest.release.clone());
        self.packages.entry(package.manifest.name.clone()).or_default().insert(release, package);
    }

    /// A library that refers to package directories in place, for checks and
    /// tests that should not install anything.
    pub fn in_place(directories: &[&Path]) -> Result<Library> {
        let mut library = Library::default();
        for directory in directories {
            library.add(inspect(directory)?);
        }
        Ok(library)
    }

    /// A library that contains only this package.
    pub fn of(package: Installed) -> Library {
        let mut library = Library::default();
        library.add(package);
        library
    }

    pub fn iter(&self) -> impl Iterator<Item = &Installed> {
        self.packages.values().flat_map(BTreeMap::values)
    }

    /// The given release, or the highest installed one.
    pub fn find(&self, name: &str, release: Option<&str>) -> Result<&Installed> {
        check_name("package", name)?;
        let releases = self.packages.get(name);
        let found = match release {
            Some(r) => releases.and_then(|x| x.get(&(release_order(r), r.to_string()))),
            None => releases.and_then(|x| x.values().next_back()),
        };
        found.ok_or_else(|| {
            let wanted = release.map(|r| format!(" {r}")).unwrap_or_default();
            ConfigError(format!("package {name}{wanted} is not installed"))
        })
    }

    /// Compares the files of an installed package with the recorded digest.
    pub fn verify(&self, package: &Installed) -> Result<()> {
        let now = digest(&package.directory, &list(&package.directory)?)?;
        ensure(now == package.digest, || {
            let m = &package.manifest;
            format!("installed package {} {} was modified after installation", m.name, m.release)
        })
    }

    /// Copies a package into the library. Installing identical contents again
    /// is allowed; different contents need a new release number.
    pub fn install(&mut self, source: &Path) -> Result<Installed> {
        let package = inspect(source)?;
        let (name, release) = (&package.manifest.name, &package.manifest.release);
        if let Ok(existing) = self.find(name, Some(release)) {
            ensure(existing.digest == package.digest, || {
                format!(
                    "{name} {release} is already installed with different contents; increase the release"
                )
            })?;
            self.verify(existing)?;
            return Ok(existing.clone());
        }
        if let Some(other) = self.packages.get(name).and_then(|all| {
            all.values().find(|p| release_order(&p.manifest.release) == release_order(release))
        }) {
            return fail(format!(
                "{name} {release} has the same version number as {}",
                other.manifest.release
            ));
        }
        let parent = self.root.join(name);
        private_directory(&parent)?;
        let temporary = parent.join(format!(".new-{release}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temporary);
        let files = temporary.join("files");
        let copied = copy(source, &files).and_then(|()| {
            let copy = inspect(&files)?;
            ensure(copy.digest == package.digest, || {
                "the package changed while it was copied".into()
            })?;
            io(&temporary, fs::write(temporary.join("digest"), format!("{}\n", package.digest)))?;
            let place = parent.join(release);
            io(&place, fs::rename(&temporary, &place))
        });
        if copied.is_err() {
            let _ = fs::remove_dir_all(&temporary);
        }
        copied?;
        let installed =
            Installed { directory: parent.join(release).join("files"), ..package.clone() };
        self.add(installed.clone());
        Ok(installed)
    }

    /// Deletes an installed release. The caller checks that nothing uses it.
    pub fn remove(&mut self, name: &str, release: &str) -> Result<()> {
        let package = self.find(name, Some(release))?;
        let place = package.directory.parent().expect("inside the library").to_path_buf();
        ensure(place.starts_with(&self.root) && !self.root.as_os_str().is_empty(), || {
            "only installed packages can be removed".into()
        })?;
        io(&place, fs::remove_dir_all(&place))?;
        self.packages
            .get_mut(name)
            .expect("found above")
            .remove(&(release_order(release), release.to_string()));
        Ok(())
    }
}

fn copy(source: &Path, target: &Path) -> Result<()> {
    private_directory(target)?;
    for file in list(source)? {
        let to = target.join(&file.name);
        private_directory(to.parent().expect("inside the target"))?;
        let bytes = io(&to, fs::copy(source.join(&file.name), &to))?;
        ensure(bytes == file.bytes, || format!("{} changed while it was copied", file.name))?;
        let mode = if file.executable { 0o500 } else { 0o400 };
        io(&to, fs::set_permissions(&to, fs::Permissions::from_mode(mode)))?;
    }
    Ok(())
}

fn subdirectories(path: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in io(path, fs::read_dir(path))? {
        let entry = io(path, entry)?;
        if io(path, entry.file_type())?.is_dir()
            && let Ok(name) = entry.file_name().into_string()
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}
