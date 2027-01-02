//! Notices that packages were installed, updated or removed.
//!
//! The file watcher leaves out the directories of dependencies, which can contain hundreds of
//! thousands of files, and servers do not notice such changes in time, if at all. Pyright reports a
//! missing import for as long as it runs, and TypeScript servers do so for a while.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::daemon::registry::{find_executable_in_dir, ResolvedServer};
use crate::daemon::root::{metadata_on_disk, Language};
use crate::daemon::trust::{WorkspaceTrust, VENV_DIRS};

/// Files that package managers write to `node_modules` each time they change anything in it.
const INSTALL_RECORDS: [&str; 5] = [
    // npm
    ".package-lock.json",
    // pnpm
    ".modules.yaml",
    // Yarn
    ".yarn-state.yml",
    ".yarn-integrity",
    // Bun, with isolated installs
    ".bun",
];

/// Directories below a Python environment that contain one with packages for every version.
const LIBRARY_DIRS: [&str; 2] = ["lib", "lib64"];

/// Directories with the packages of a Python environment or version. The second one belongs to
/// Debian.
const PACKAGE_DIRS: [&str; 2] = ["site-packages", "dist-packages"];

/// The places where the packages of a project are installed, and what was there at some point.
#[derive(Debug)]
pub struct Dependencies {
    language: Language,
    /// Directories that may contain installed packages, or Python environments, whether they exist
    /// or not.
    places: Vec<PathBuf>,
    installed: Vec<(PathBuf, SystemTime)>,
}

impl Dependencies {
    /// Remembers what is installed for `server`, or returns `None` if it notices changes itself.
    pub fn of(server: &ResolvedServer, language: Language) -> Option<Self> {
        let trust = server.trust.as_ref()?;
        let places = match language {
            _ if language.is_script() => trust.dirs().to_vec(),
            Language::Dart | Language::Php => trust.dirs().to_vec(),
            Language::Python => python_environments(server, trust),
            // Their packages are in a directory of the user, named by files that are watched.
            _ => return None,
        };
        let installed = installed_in(&places, language);
        Some(Self {
            language,
            places,
            installed,
        })
    }

    /// Returns true if anything was installed, updated or removed since.
    pub fn have_changed(&self) -> bool {
        installed_in(&self.places, self.language) != self.installed
    }
}

/// Returns what tells whether the packages in `places` are still the same.
fn installed_in(places: &[PathBuf], language: Language) -> Vec<(PathBuf, SystemTime)> {
    let records = places.iter().flat_map(|place| match language {
        Language::Python => python_records(place),
        // What `dart pub get` and Composer write in the end.
        Language::Dart => vec![place.join(".dart_tool/package_config.json")],
        Language::Php => vec![place.join("vendor/composer/installed.json")],
        _ => node_records(&place.join("node_modules")),
    });
    records
        .filter_map(|path| {
            let modified = metadata_on_disk(&path)?.modified().ok()?;
            Some((path, modified))
        })
        .collect()
}

/// Returns the records of package managers in `node_modules`. Without any, the directory itself
/// tells at least which packages come and go. Otherwise it does not count, because tools create
/// caches in it.
fn node_records(node_modules: &Path) -> Vec<PathBuf> {
    let records = INSTALL_RECORDS.map(|name| node_modules.join(name));
    let mut records: Vec<_> = records
        .into_iter()
        .filter(|record| metadata_on_disk(record).is_some())
        .collect();
    if records.is_empty() {
        records.push(node_modules.to_path_buf());
    }
    records
}

/// Returns the directories with the packages of a Python `environment`, and the file that tells
/// that it was created anew. Every package has an entry with its version in there.
fn python_records(environment: &Path) -> Vec<PathBuf> {
    let mut records = vec![environment.join("pyvenv.cfg")];
    // Windows, where names are the same in upper and lower case.
    let mut libraries = vec![environment.join("Lib")];
    if !cfg!(windows) {
        for library in LIBRARY_DIRS.map(|name| environment.join(name)) {
            let entries = fs::read_dir(library).into_iter().flatten().flatten();
            let mut versions: Vec<_> = entries
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("python"))
                .map(|entry| entry.path())
                .collect();
            versions.sort();
            libraries.extend(versions);
        }
    }
    for library in libraries {
        records.extend(PACKAGE_DIRS.map(|name| library.join(name)));
    }
    records
}

/// Returns the Python environments that `server` may take packages from.
fn python_environments(server: &ResolvedServer, trust: &WorkspaceTrust) -> Vec<PathBuf> {
    let conventional = trust
        .dirs()
        .iter()
        .flat_map(|dir| VENV_DIRS.map(|venv| dir.join(venv)));
    let is_named = |name: &OsStr| name == "VIRTUAL_ENV" || name == "CONDA_PREFIX";
    let activated = server
        .environment
        .iter()
        .filter(|(name, _)| is_named(name))
        .map(|(_, dir)| PathBuf::from(dir));
    let path = server.path_env.as_deref().unwrap_or_default();
    let of_interpreter = std::env::split_paths(path)
        .find(|dir| {
            let names = ["python3", "python"];
            names
                .iter()
                .any(|name| find_executable_in_dir(dir, name).is_some())
        })
        .map(|dir| {
            let is_bin = dir
                .file_name()
                .is_some_and(|name| name == "bin" || name.eq_ignore_ascii_case("Scripts"));
            match dir.parent() {
                Some(environment) if is_bin => environment.to_path_buf(),
                _ => dir,
            }
        });
    let mut found: Vec<PathBuf> = Vec::new();
    for environment in conventional.chain(activated).chain(of_interpreter) {
        // Servers do without what the user does not trust.
        if !found.contains(&environment) && trust.allows(&environment) {
            found.push(environment);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::daemon::registry::{GlobalConfig, ResolutionSource};

    struct Project {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        bin: PathBuf,
    }

    impl Project {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let top = fs::canonicalize(tmp.path()).unwrap();
            let [root, bin] = ["root", "tools"].map(|name| top.join(name));
            fs::create_dir_all(root.join("package")).unwrap();
            fs::create_dir_all(root.join(".git")).unwrap();
            fs::create_dir_all(&bin).unwrap();
            Self {
                _tmp: tmp,
                root,
                bin,
            }
        }

        /// What is installed for a server in the package now.
        fn dependencies(&self, language: Language, is_trusted: bool) -> Dependencies {
            let global = GlobalConfig {
                trusted_workspaces: is_trusted.then(|| self.root.clone()).into_iter().collect(),
                ..GlobalConfig::default()
            };
            let server = ResolvedServer {
                preset_id: "server".to_string(),
                executable: self.bin.join("server"),
                args: Vec::new(),
                source: ResolutionSource::SystemPath,
                path_env: Some(self.bin.clone().into_os_string()),
                environment: Vec::new(),
                trust: Some(WorkspaceTrust::new(&self.root.join("package"), &global)),
                custom: None,
            };
            Dependencies::of(&server, language).unwrap()
        }

        /// Creates a file as if some time had passed since anything else was written.
        fn write_later(&self, file: &Path) {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
            let later = SystemTime::now() + Duration::from_secs(5);
            let options = fs::File::options().write(true).open(file).unwrap();
            options.set_modified(later).unwrap();
        }
    }

    #[test]
    fn installing_node_packages_is_noticed_anywhere_in_the_repository() {
        let project = Project::new();
        let dependencies = || project.dependencies(Language::TypeScript, false);
        let before = dependencies();
        assert!(!before.have_changed());
        let modules = project.root.join("node_modules");
        fs::create_dir_all(modules.join("left-pad")).unwrap();
        assert!(before.have_changed());

        let record = modules.join(".package-lock.json");
        project.write_later(&record);
        let before = dependencies();
        // Tools put their caches there.
        fs::create_dir_all(modules.join(".cache")).unwrap();
        assert!(!before.have_changed());
        fs::write(&record, "{}").unwrap();
        assert!(before.have_changed());

        let before = dependencies();
        let own = project.root.join("package/node_modules/.modules.yaml");
        project.write_later(&own);
        assert!(before.have_changed());
        let before = dependencies();
        fs::remove_dir_all(own.parent().unwrap()).unwrap();
        assert!(before.have_changed());
    }

    #[test]
    fn installing_python_packages_is_noticed_in_environments_that_are_used() {
        let project = Project::new();
        let venv = project.root.join(".venv");
        let packages = venv.join(if cfg!(windows) {
            "Lib/site-packages"
        } else {
            "lib/python3.14/site-packages"
        });
        let dependencies = |is_trusted| project.dependencies(Language::Python, is_trusted);
        let [untrusted, trusted] = [false, true].map(dependencies);
        fs::create_dir_all(&packages).unwrap();
        assert!(trusted.have_changed());
        // The server does not look into this one.
        assert!(!untrusted.have_changed());

        let trusted = dependencies(true);
        assert!(!trusted.have_changed());
        project.write_later(&venv.join("pyvenv.cfg"));
        assert!(trusted.have_changed());
        let trusted = dependencies(true);
        std::thread::sleep(Duration::from_millis(20));
        fs::create_dir(packages.join("left_pad")).unwrap();
        assert!(trusted.have_changed());
    }

    #[test]
    fn the_environment_of_the_first_interpreter_counts() {
        let mut project = Project::new();
        let prefix = project.bin.clone();
        project.bin = prefix.join(if cfg!(windows) { "Scripts" } else { "bin" });
        let python = project
            .bin
            .join(format!("python{}", std::env::consts::EXE_SUFFIX));
        fs::create_dir_all(&project.bin).unwrap();
        fs::write(&python, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&python, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let before = project.dependencies(Language::Python, false);
        project.write_later(&prefix.join("pyvenv.cfg"));
        assert!(before.have_changed());
    }
}
