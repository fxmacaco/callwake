//! How to run tests in languages whose tools take files, or names that a file tells.

use std::path::{Path, PathBuf};

use crate::daemon::files::read_text_within;
use crate::daemon::root::{find_manifest, Language};
use crate::tools::affected::{closest_with, Plan, Planned};
use crate::tools::build_tests::{is_java_test, java_test};
use crate::tools::dependents::project_dir;
use crate::tools::path_filter::is_test_file;

/// Runs all files of minitest or test-unit that are given to it.
const RUBY_LOADER: &str = "ARGV.each { |file| require File.expand_path(file) }";

/// Returns how to run the tests in `file`, which has to be in the directory `root`.
pub(super) fn plan(file: &Path, language: Language, root: &Path) -> Planned {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let stem = name.split('.').next().unwrap_or_default().to_string();
    let is_test = is_test_file(&name.to_ascii_lowercase());
    let text = || read_text_within(root, file).unwrap_or_default();
    match language {
        Language::Dart if is_test => {
            let Some(dir) = closest_with(file, root, &["pubspec.yaml"]) else {
                return Planned::NoRunner;
            };
            let manifest = read_text_within(root, &dir.join("pubspec.yaml")).unwrap_or_default();
            let program = match manifest.contains("sdk: flutter") {
                true => "flutter",
                false => "dart",
            };
            let path = below(file, &dir);
            // A program by itself. The runner comes with one of these packages.
            let has_runner = ["package:test/", "package:flutter_test/"];
            if program == "dart" && !has_runner.iter().any(|name| text().contains(name)) {
                return Planned::alone(Plan::new(&dir, program, &["run", &path]));
            }
            Planned::run(Plan::new(&dir, program, &["test"]), path)
        }
        Language::Php if stem.ends_with("Test") => php(file, &stem, root),
        Language::Lua if is_test => {
            let dir = closest_with(file, root, &[".busted", ".luarc.json", ".luacov"]);
            let dir = dir.unwrap_or_else(|| project_dir(file, root));
            let path = below(file, &dir);
            if name.contains("_spec.") {
                return Planned::run(Plan::new(&dir, "busted", &[]), path);
            }
            match text().contains("luaunit") {
                true => Planned::alone(Plan::new(&dir, "lua", &[&path])),
                false => Planned::NoRunner,
            }
        }
        Language::Elixir if is_test && name.ends_with(".exs") => {
            match closest_with(file, root, &["mix.exs"]) {
                Some(dir) => {
                    let path = below(file, &dir);
                    Planned::run(Plan::new(&dir, "mix", &["test"]), path)
                }
                None => Planned::NoRunner,
            }
        }
        Language::Swift => {
            let Some(dir) = closest_with(file, root, &["Package.swift"]) else {
                return match stem.ends_with("Tests") {
                    true => Planned::NoRunner,
                    false => Planned::NoTest,
                };
            };
            // `Tests/ShopTests/CartTests.swift`
            let path = below(file, &dir);
            match path.split('/').collect::<Vec<_>>().as_slice() {
                ["Tests", target, _, ..] => {
                    Planned::run(Plan::new(&dir, "swift", &["test"]), (*target).to_string())
                }
                _ => Planned::NoTest,
            }
        }
        // As in Rust, tests are among the code that they test.
        Language::Zig => {
            let is_start = |line: &str| {
                let rest = line.trim_start().strip_prefix("test");
                rest.is_some_and(|rest| rest.starts_with([' ', '"', '{']) && rest.contains('{'))
            };
            if !text().lines().any(is_start) {
                return Planned::NoTest;
            }
            let Some(dir) = closest_with(file, root, &["build.zig"]) else {
                let dir = project_dir(file, root);
                return Planned::alone(Plan::new(&dir, "zig", &["test", &below(file, &dir)]));
            };
            let build = read_text_within(root, &dir.join("build.zig")).unwrap_or_default();
            match build.contains("step(\"test\"") {
                true => Planned::alone(Plan::new(&dir, "zig", &["build", "test"])),
                false => Planned::alone(Plan::new(&dir, "zig", &["test", &below(file, &dir)])),
            }
        }
        Language::Scala => scala(file, &stem, root),
        Language::Ruby if is_test => ruby(file, &name, root),
        Language::PowerShell if is_test => {
            let dir = project_dir(file, root);
            let path = below(file, &dir);
            let arguments = ["-NoProfile", "-NonInteractive", "-Command"];
            Planned::run(Plan::new(&dir, "pwsh", &arguments), path)
        }
        Language::Bash if is_test => {
            let dir = project_dir(file, root);
            Planned::alone(Plan::new(&dir, "bash", &[&below(file, &dir)]))
        }
        Language::Luau | Language::Custom(_) if is_test => Planned::NoRunner,
        _ => Planned::NoTest,
    }
}

/// Returns the path of `file` in `dir`, with forward slashes.
fn below(file: &Path, dir: &Path) -> String {
    let path = file.strip_prefix(dir).unwrap_or(file);
    path.to_string_lossy().replace('\\', "/")
}

/// Returns the closest directory around `file` for which `is_wanted` is true.
fn closest(file: &Path, root: &Path, is_wanted: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let dirs = file.ancestors().skip(1);
    let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
    dirs.find(|dir| is_wanted(dir)).map(Path::to_path_buf)
}

/// Both runners take the names of classes, which are those of their files.
fn php(file: &Path, class: &str, root: &Path) -> Planned {
    for runner in ["vendor/bin/pest", "vendor/bin/phpunit"] {
        if let Some(dir) = closest(file, root, |dir| dir.join(runner).is_file()) {
            return Planned::run(Plan::new(&dir, "php", &[runner]), class.to_string());
        }
    }
    Planned::NoRunner
}

fn scala(file: &Path, stem: &str, root: &Path) -> Planned {
    let is_test = is_java_test(stem) || stem.ends_with("Spec") || stem.ends_with("Suite");
    if !is_test {
        return Planned::NoTest;
    }
    let dirs = file.ancestors().skip(1);
    let dirs = dirs.take_while(|dir| dir.starts_with(root));
    // The outermost one has the whole build.
    if let Some(dir) = dirs.filter(|dir| dir.join("build.sbt").is_file()).last() {
        return Planned::run(Plan::new(dir, "sbt", &["--batch"]), stem.to_string());
    }
    if let Some(dir) = closest_with(file, root, &["project.scala"]) {
        let plan = Plan::new(&dir, "scala-cli", &["test", "."]);
        return Planned::run(plan, stem.to_string());
    }
    match java_test(file, root) {
        Some(test) => Planned::of_java(test),
        None => Planned::NoRunner,
    }
}

fn ruby(file: &Path, name: &str, root: &Path) -> Planned {
    let is_project = |dir: &Path| {
        let names = ["Gemfile", "*.gemspec", "Rakefile", ".rspec"];
        names.iter().any(|name| find_manifest(dir, name).is_some())
    };
    let dir = closest(file, root, is_project).unwrap_or_else(|| project_dir(file, root));
    let path = below(file, &dir);
    let gems = read_text_within(root, &dir.join("Gemfile")).ok();
    if name.ends_with("_spec.rb") {
        return Planned::run(
            match gems {
                Some(_) => Plan::new(&dir, "bundle", &["exec", "rspec"]),
                None => Plan::new(&dir, "rspec", &[]),
            },
            path,
        );
    }
    if dir.join("bin/rails").is_file() {
        return Planned::run(Plan::new(&dir, "ruby", &["bin/rails", "test"]), path);
    }
    let load = ["-Ilib", "-Itest", "-e", RUBY_LOADER];
    Planned::run(
        match gems {
            Some(_) => Plan::new(&dir, "bundle", &[&["exec", "ruby"][..], &load].concat()),
            None => Plan::new(&dir, "ruby", &load),
        },
        path,
    )
}

/// Returns the arguments with which the `program` of a plan that was made here runs `targets`, or
/// `None` if it takes them as they are.
pub(super) fn arguments(program: &str, targets: &[String]) -> Option<Vec<String>> {
    let quoted = |target: &String| format!("'{}'", target.replace('\'', "''"));
    Some(match program {
        // A pattern for `Shop\CartTest::testTotal`.
        "php" => {
            let pattern = match targets {
                [class] => format!("{class}::"),
                classes => format!("({})::", classes.join("|")),
            };
            vec!["--filter".to_string(), pattern]
        }
        "swift" => {
            let targets = targets.iter().cloned();
            targets
                .flat_map(|target| ["--filter".to_string(), target])
                .collect()
        }
        "sbt" => {
            let classes = targets.iter().map(|class| format!("*{class}"));
            vec![format!(
                "testOnly {}",
                classes.collect::<Vec<_>>().join(" ")
            )]
        }
        "scala-cli" => {
            let only = match targets {
                [class] => class.clone(),
                // There is no way to name several.
                _ => String::new(),
            };
            vec!["--test-only".to_string(), format!("*{only}*")]
        }
        // Only the newest versions of Pester can set the exit code themselves.
        "pwsh" => {
            let paths: Vec<String> = targets.iter().map(quoted).collect();
            vec![format!(
                "$tests = Invoke-Pester -PassThru {}; exit $tests.FailedCount",
                paths.join(",")
            )]
        }
        _ => return None,
    })
}

/// Returns the language among whose tools the `program` of a plan is looked for.
pub(super) fn language_of(program: &str) -> Option<Language> {
    Some(match program {
        "dart" | "flutter" => Language::Dart,
        "php" => Language::Php,
        "busted" | "lua" => Language::Lua,
        "mix" => Language::Elixir,
        "swift" => Language::Swift,
        "zig" => Language::Zig,
        "sbt" | "scala-cli" => Language::Scala,
        "ruby" | "rspec" | "bundle" => Language::Ruby,
        "pwsh" => Language::PowerShell,
        "bash" => Language::Bash,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// Writes files and returns the command for the tests in the first one.
    fn command(files: &[(&str, &str)]) -> Option<String> {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for (name, text) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let file = root.join(files[0].0);
        match plan(&file, Language::from_path(&file).unwrap(), &root) {
            Planned::NoTest => None,
            Planned::NoRunner => Some("?".to_string()),
            Planned::Run(plan, target) => {
                let targets: Vec<String> = target.into_iter().collect();
                let targets = arguments(plan.program, &targets)
                    .filter(|_| !targets.is_empty())
                    .unwrap_or(targets);
                let dir = plan.dir.strip_prefix(&root).unwrap().to_string_lossy();
                let dir = dir.replace('\\', "/");
                Some(format!("{dir}$ {}", plan.command_line(&targets)))
            }
        }
    }

    #[test]
    fn tests_of_each_language_have_a_command() {
        for (files, expected) in [
            (
                vec![
                    ("a/test/cart_test.dart", "import 'package:test/test.dart';"),
                    ("a/pubspec.yaml", "name: a"),
                ],
                "a$ dart test test/cart_test.dart",
            ),
            (
                vec![("test/cart_test.dart", ""), ("pubspec.yaml", "name: a")],
                "$ dart run test/cart_test.dart",
            ),
            (
                vec![
                    ("test/cart_test.dart", ""),
                    (
                        "pubspec.yaml",
                        "dependencies:\n  flutter:\n    sdk: flutter\n",
                    ),
                ],
                "$ flutter test test/cart_test.dart",
            ),
            (
                vec![("tests/Unit/CartTest.php", ""), ("vendor/bin/phpunit", "")],
                "$ php vendor/bin/phpunit --filter CartTest::",
            ),
            (
                vec![("spec/cart_spec.lua", ""), (".busted", "")],
                "$ busted spec/cart_spec.lua",
            ),
            (
                vec![("apps/a/test/cart_test.exs", ""), ("apps/a/mix.exs", "")],
                "apps/a$ mix test test/cart_test.exs",
            ),
            (
                vec![
                    ("Tests/ShopTests/CartTests.swift", ""),
                    ("Package.swift", ""),
                ],
                "$ swift test --filter ShopTests",
            ),
            (
                vec![
                    ("src/cart.zig", "test \"total\" {\n}\n"),
                    ("build.zig", "const t = b.step(\"test\", \"Run tests\");"),
                ],
                "$ zig build test",
            ),
            (vec![("cart.zig", "test {\n}\n")], "$ zig test cart.zig"),
            (
                vec![
                    ("core/src/test/scala/CartSpec.scala", ""),
                    ("core/build.sbt", ""),
                    ("build.sbt", ""),
                ],
                "$ sbt --batch \"testOnly *CartSpec\"",
            ),
            (
                vec![("spec/cart_spec.rb", ""), ("Gemfile", "")],
                "$ bundle exec rspec spec/cart_spec.rb",
            ),
            (
                vec![
                    ("test/cart_test.rb", ""),
                    ("Gemfile", ""),
                    ("bin/rails", ""),
                ],
                "$ ruby bin/rails test test/cart_test.rb",
            ),
            (
                vec![("tests/Cart.Tests.ps1", "")],
                "$ pwsh -NoProfile -NonInteractive -Command \"$tests = Invoke-Pester -PassThru \
                 'tests/Cart.Tests.ps1'; exit $tests.FailedCount\"",
            ),
            (vec![("test_cart.sh", "")], "$ bash test_cart.sh"),
            (vec![("cart.spec.luau", "")], "?"),
        ] {
            assert_eq!(command(&files).as_deref(), Some(expected), "{}", files[0].0);
        }
        for file in [
            "lib/cart.dart",
            "Latest.php",
            "cart.zig",
            "Cart.scala",
            "cart.sh",
        ] {
            assert_eq!(command(&[(file, "")]), None, "{file}");
        }
    }

    #[test]
    fn several_tests_take_one_command() {
        let targets = ["CartTest".to_string(), "PriceTest".to_string()];
        let of = |program: &str| arguments(program, &targets).unwrap().join(" ");
        assert_eq!(of("php"), "--filter (CartTest|PriceTest)::");
        assert_eq!(of("swift"), "--filter CartTest --filter PriceTest");
        assert_eq!(of("sbt"), "testOnly *CartTest *PriceTest");
        assert_eq!(arguments("dart", &targets), None);
    }
}
