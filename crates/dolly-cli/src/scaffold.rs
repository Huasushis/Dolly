//! `dolly module new`: a small package that already works.

use crate::Language;
use dolly_host::{HostError, Result};
use std::fs;
use std::path::Path;

/// Files of a new package. `@NAME@` is replaced by the package name.
type Files = &'static [(&'static str, &'static str)];

const PYTHON: Files = &[
    ("dolly-package.json", include_str!("../templates/python/dolly-package.json")),
    ("main.py", include_str!("../templates/python/main.py")),
    ("dolly_module.py", include_str!("../../../sdk/python/dolly_module.py")),
    ("tests/multiplies.json", include_str!("../templates/tests/multiplies.json")),
    ("tests/survives-restart.json", include_str!("../templates/tests/survives-restart.json")),
];

const NODE: Files = &[
    ("dolly-package.json", include_str!("../templates/node/dolly-package.json")),
    ("main.mjs", include_str!("../templates/node/main.mjs")),
    ("dolly-module.mjs", include_str!("../../../sdk/node/dolly-module.mjs")),
    ("tests/multiplies.json", include_str!("../templates/tests/multiplies.json")),
    ("tests/survives-restart.json", include_str!("../templates/tests/survives-restart.json")),
];

const RUST: Files = &[
    ("Cargo.toml", include_str!("../templates/rust/Cargo.toml.txt")),
    (".gitignore", "/target\n"),
    ("build.sh", include_str!("../templates/rust/build.sh")),
    ("src/main.rs", include_str!("../templates/rust/main.rs.txt")),
    // Building a new module should use the same client that was tested with this host.
    ("sdk/Cargo.toml", include_str!("../../../sdk/rust/Cargo.toml")),
    ("sdk/LICENSE", include_str!("../../../LICENSE")),
    ("sdk/src/lib.rs", include_str!("../../../sdk/rust/src/lib.rs")),
    ("sdk/src/connection.rs", include_str!("../../../sdk/rust/src/connection.rs")),
    ("package/dolly-package.json", include_str!("../templates/rust/dolly-package.json")),
    ("package/tests/multiplies.json", include_str!("../templates/tests/multiplies.json")),
    (
        "package/tests/survives-restart.json",
        include_str!("../templates/tests/survives-restart.json"),
    ),
];

pub fn create(directory: &Path, language: Language, name: Option<&str>) -> Result<()> {
    let own = directory.file_name().unwrap_or_default().to_string_lossy();
    let name = name.unwrap_or(&own);
    if !dolly_graph::is_name(name) {
        return Err(HostError(format!(
            "{name:?} is not a package name: a letter, then letters, digits, '_' or '-'. \
             Choose one with --name"
        )));
    }
    let files = match language {
        Language::Python => PYTHON,
        Language::Node => NODE,
        Language::Rust => RUST,
    };
    let write = || -> std::io::Result<()> {
        // Never write into a directory that already has contents.
        fs::create_dir(directory)?;
        for (path, text) in files {
            let path = directory.join(path);
            fs::create_dir_all(path.parent().expect("inside the directory"))?;
            fs::write(path, text.replace("@NAME@", name))?;
        }
        Ok(())
    };
    write().map_err(|e| HostError(format!("{}: {e}", directory.display())))
}
