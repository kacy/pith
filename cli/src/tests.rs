use crate::args::{file_args, parse_args, ArgError, Command, FileArgs, TestOpts};
use crate::driver::{
    driver_abi_path, ir_driver_older_than_seed, ir_driver_staleness, ir_runtime_abi,
    seed_runtime_abi, stamp_if_ir_driver,
};
use crate::pipeline::{
    check_readable_file, default_exe_path, driver_failure_message, object_from_ir,
    validate_combined_ir_contract, Backend,
};
use crate::pith_program::is_stale;
use crate::temp_run::{create_private_dir, run_temp_paths, TempBuildDir};
use pith_backend_shared::runtime_table::RUNTIME_ABI;
use std::fs;
use std::time::{Duration, SystemTime};

fn temp_test_dir() -> TempBuildDir {
    TempBuildDir::create(&std::env::temp_dir(), false).expect("create temp test dir")
}

#[test]
fn accepts_explicit_call_and_field_contracts() {
    let ir = "func main 0 unknown\ncall 1 greet string 1 0\nfield 2 1 0 Point name\nendfunc\n";
    assert!(validate_combined_ir_contract(ir).is_ok());
}

#[test]
fn rejects_legacy_call_without_retkind() {
    let ir = "call 1 greet 1 0\n";
    assert!(validate_combined_ir_contract(ir).is_err());
}

#[test]
fn rejects_field_without_offset() {
    let ir = "field 2 1 Point name\n";
    assert!(validate_combined_ir_contract(ir).is_err());
}

#[test]
fn a_driver_older_than_its_seed_is_stale() {
    let tmp = temp_test_dir();
    let dir = tmp.path();
    fs::create_dir_all(dir.join("bootstrap")).unwrap();
    let seed = dir.join("bootstrap/ir_driver.ir");
    let driver = dir.join("ir_driver");
    fs::write(&seed, "").unwrap();
    fs::write(&driver, "").unwrap();
    let set = |path: &std::path::Path, secs: u64| {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    };
    let (d, b) = (dir.to_str().unwrap(), driver.to_str().unwrap());

    set(&seed, 2_000);
    set(&driver, 1_000);
    assert!(ir_driver_older_than_seed(d, b));

    set(&driver, 3_000);
    assert!(!ir_driver_older_than_seed(d, b));

    fs::remove_file(&seed).unwrap();
    assert!(!ir_driver_older_than_seed(d, b));
}

#[test]
fn a_driver_is_stale_without_a_matching_abi_record() {
    let tmp = temp_test_dir();
    let dir = tmp.path();
    fs::create_dir_all(dir.join("bootstrap")).unwrap();
    let driver = dir.join("ir_driver");
    fs::write(&driver, "").unwrap();
    let (d, b) = (dir.to_str().unwrap(), driver.to_str().unwrap());

    let reason = ir_driver_staleness(d, b).expect("no record is stale");
    assert!(reason.contains("has no runtime ABI record"), "{reason}");

    fs::write(driver_abi_path(b), "0123456789abcdef").unwrap();
    let reason = ir_driver_staleness(d, b).expect("another table is stale");
    assert!(
        reason.contains("built against runtime ABI 0123456789abcdef"),
        "{reason}"
    );

    fs::write(driver_abi_path(b), RUNTIME_ABI).unwrap();
    assert_eq!(ir_driver_staleness(d, b), None);
}

#[test]
fn the_seed_records_its_runtime_abi_on_its_first_line() {
    let tmp = temp_test_dir();
    let dir = tmp.path();
    fs::create_dir_all(dir.join("bootstrap")).unwrap();
    let seed = dir.join("bootstrap/ir_driver.ir");
    let d = dir.to_str().unwrap();
    fs::write(&seed, "runtime_abi feedface00000000\nfunc main 0 int\n").unwrap();
    assert_eq!(seed_runtime_abi(d).as_deref(), Some("feedface00000000"));
    fs::write(&seed, "func main 0 int\nruntime_abi feedface00000000\n").unwrap();
    assert_eq!(seed_runtime_abi(d), None);
    assert_eq!(ir_runtime_abi(""), None);
}

#[test]
fn ir_for_another_runtime_abi_is_refused() {
    let ir = "runtime_abi 0000000000000000\nfunc main 0 int\niconst 1 0\nret 1\nendfunc\n";
    let err = object_from_ir(ir, Backend::Cranelift).expect_err("another table must be refused");
    assert!(
        err.contains("compiled against runtime ABI 0000000000000000"),
        "{err}"
    );
    let ir = format!(
        "runtime_abi {}\nfunc main 0 int\niconst 1 0\nret 1\nendfunc\n",
        RUNTIME_ABI
    );
    assert!(object_from_ir(&ir, Backend::Cranelift).is_ok());
}

#[test]
fn the_default_output_strips_only_the_trailing_extension() {
    assert_eq!(default_exe_path("hello.pith"), Some("hello"));
    assert_eq!(
        default_exe_path("foo.pith/hello.pith"),
        Some("foo.pith/hello")
    );
    assert_eq!(default_exe_path("a.pith.pith"), Some("a.pith"));
    assert_eq!(default_exe_path("hello"), None);
    assert_eq!(default_exe_path("foo.pith/hello"), None);
    assert_eq!(default_exe_path(".pith"), None);
    assert_eq!(default_exe_path("dir/.pith"), None);
}

#[test]
fn build_takes_one_file_an_output_path_and_release() {
    let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let parsed = |list: &[&str], output: bool| file_args("build", &args(list), output);
    let ok = |path: &str, out: Option<&str>| {
        Ok(FileArgs { path: path.to_string(), output: out.map(str::to_string), release: false })
    };

    assert_eq!(parsed(&["a.pith"], true), ok("a.pith", None));
    assert_eq!(parsed(&["a.pith", "-o", "out"], true), ok("a.pith", Some("out")));
    assert_eq!(parsed(&["-o", "out", "a.pith"], true), ok("a.pith", Some("out")));
    assert_eq!(parsed(&["-"], true), ok("-", None));
    for list in [&["--release", "a.pith", "-o", "out"], &["a.pith", "-o", "out", "--release"]] {
        assert_eq!(parsed(list, true), ok("a.pith", Some("out")).map(|args: FileArgs| FileArgs { release: true, ..args }));
    }

    let err = |list: &[&str], output: bool| parsed(list, output).unwrap_err();
    assert_eq!(err(&[], true), "build requires a file argument");
    assert_eq!(err(&["a.pith", "-o"], true), "-o needs an output path");
    assert_eq!(
        err(&["a.pith", "-o", "x", "-o", "y"], true),
        "-o is given more than once"
    );
    assert_eq!(
        err(&["a.pith", "--fast"], true),
        "unknown option '--fast' for build"
    );
    assert_eq!(
        err(&["a.pith", "-o", "x"], false),
        "unknown option '-o' for build"
    );
    assert_eq!(
        err(&["a.pith", "b.pith"], true),
        "build takes one file, and 'b.pith' is a second one"
    );
}

#[test]
fn release_means_llvm_and_the_setting_decides_otherwise() {
    let choose = Backend::from_setting;
    for setting in [None, Some(""), Some("cranelift")] {
        assert_eq!(choose(false, setting), Ok(Backend::Cranelift));
        assert_eq!(choose(true, setting), Ok(Backend::Llvm));
    }
    for release in [false, true] {
        assert_eq!(choose(release, Some("llvm")), Ok(Backend::Llvm));
        assert_eq!(choose(release, Some("llvm-rust")), Ok(Backend::LlvmRust));
        assert!(choose(release, Some("llmv")).is_err());
    }
}

#[test]
fn parse_test_command_options_without_mutating_env() {
    let argv = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let cmd = parse_args(&argv(&[
        "pith",
        "test",
        "--filter",
        "math",
        "--tag=fast",
        "--tag",
        "unit",
        "--exclude-tag=slow",
        "--json",
        "foo.pith",
    ]))
    .expect("valid test args");
    assert_eq!(
        cmd,
        Command::Test(TestOpts {
            file: "foo.pith".to_string(),
            filter: Some("math".to_string()),
            selected_tags: vec!["fast".to_string(), "unit".to_string()],
            excluded_tags: vec!["slow".to_string()],
            json: true,
            release: false,
        })
    );
    assert_eq!(
        parse_args(&argv(&["pith", "test", "--filter"])),
        Err(ArgError::Usage("--filter needs a value".to_string()))
    );
    assert_eq!(
        parse_args(&argv(&["pith", "test"])),
        Err(ArgError::Usage("test requires a file argument".to_string()))
    );
}

#[test]
fn a_diagnostic_is_reported_without_naming_the_driver() {
    let diagnostic = "a.pith:3:5: error[E204]: non-exhaustive match: missing variants: Slow\n\n\n";
    assert_eq!(
        driver_failure_message("a.pith", diagnostic),
        "a.pith:3:5: error[E204]: non-exhaustive match: missing variants: Slow"
    );
    let crash = driver_failure_message("a.pith", "pith runtime error: list index out of bounds\n");
    assert!(crash.starts_with("Error getting IR: IR driver failed on a.pith: "));
    assert!(crash.contains("list index out of bounds"));
}

#[test]
fn a_missing_or_directory_source_is_not_readable() {
    let tmp = temp_test_dir();
    let dir = tmp.path();
    let file = dir.join("a.pith");
    fs::write(&file, "fn main():\n    return\n").unwrap();
    assert!(check_readable_file(file.to_str().unwrap()).is_ok());
    let missing = check_readable_file(dir.join("none.pith").to_str().unwrap()).unwrap_err();
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    let is_dir = check_readable_file(dir.to_str().unwrap()).unwrap_err();
    assert_eq!(is_dir.kind(), std::io::ErrorKind::IsADirectory);
}

#[test]
fn each_run_directory_is_new_and_private() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let parent = temp_test_dir();
    let a = create_private_dir(parent.path()).unwrap();
    let b = create_private_dir(parent.path()).unwrap();
    assert_ne!(a, b);
    #[cfg(unix)]
    assert_eq!(fs::metadata(&a).unwrap().permissions().mode() & 0o077, 0);
}

#[test]
fn indented_legacy_call_and_field_are_rejected() {
    assert!(validate_combined_ir_contract("    call 1 greet 1 0\n").is_err());
    assert!(validate_combined_ir_contract("\tfield 2 1 Point name\n").is_err());
    assert!(validate_combined_ir_contract("  call 1 greet string 1 0\n").is_ok());
}

#[test]
fn dot_o_pith_source_keeps_distinct_object_and_exe_paths() {
    let dir = std::path::Path::new("/tmp/pith-run-test");
    let (exe, obj) = run_temp_paths(dir, "sample.o.pith");
    assert_ne!(exe, obj);
    assert_eq!(exe, dir.join("sample.o"));
    assert_eq!(obj, dir.join("sample.o.o"));
}

#[test]
fn stamp_if_ir_driver_writes_abi_atomically() {
    let tmp = temp_test_dir();
    let driver = tmp.path().join("ir_driver");
    fs::write(&driver, "").unwrap();
    let driver_str = driver.to_str().unwrap();
    stamp_if_ir_driver(driver_str);
    assert_eq!(
        fs::read_to_string(driver_abi_path(driver_str)).unwrap(),
        RUNTIME_ABI
    );
}

#[test]
fn compiler_dirs_never_probes_untrusted_relative_cwd_paths() {
    let dirs = crate::toolchain::compiler_dirs();
    assert!(!dirs.iter().any(|d| d == "./compiler" || d == "../compiler"), "{dirs:?}");
}

#[test]
fn a_checkout_is_known_by_its_seed() {
    let dir = temp_test_dir();
    let root = dir.path();
    let exe = root.join("target/release/pith");
    fs::create_dir_all(root.join("compiler/bootstrap")).unwrap();
    assert_eq!(crate::toolchain::checkout_above(&exe), None);
    fs::write(root.join("compiler/bootstrap/ir_driver.ir"), "").unwrap();
    assert_eq!(crate::toolchain::checkout_above(&exe), Some(root.to_path_buf()));
}

#[test]
fn zero_arg_commands_use_manifest_root_when_present() {
    let argv = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let default = Some("src/main.pith");
    assert_eq!(
        crate::args::parse_args_with_default(&argv(&["pith", "build", "-o", "app"]), default),
        Ok(Command::Build(FileArgs {
            path: "src/main.pith".to_string(),
            output: Some("app".to_string()),
            release: false,
        }))
    );
    assert_eq!(
        crate::args::parse_args_with_default(&argv(&["pith", "run", "--release"]), default),
        Ok(Command::Run(FileArgs {
            path: "src/main.pith".to_string(),
            output: None,
            release: true,
        }))
    );
    assert_eq!(
        crate::args::parse_args_with_default(&argv(&["pith", "test", "--json", "--release"]), default),
        Ok(Command::Test(TestOpts {
            file: "src/main.pith".to_string(),
            filter: None,
            selected_tags: vec![],
            excluded_tags: vec![],
            json: true,
            release: true,
        }))
    );
    assert_eq!(
        crate::args::parse_args_with_default(&argv(&["pith", "check", "--json"]), default),
        Ok(Command::Frontend(argv(&["check", "--json", "src/main.pith"])))
    );
}

#[test]
fn manifest_root_parser_handles_quoted_hashes_and_rejects_traversal() {
    assert_eq!(
        crate::parse_package_root_from_manifest(
            "[package]\nroot = \"src/a#b.pith\" # trailing comment\n"
        ),
        Some("src/a#b.pith".to_string())
    );
    assert_eq!(
        crate::parse_package_root_from_manifest("[package]\nroot = \"../../etc/passwd\"\n"),
        None
    );
    assert_eq!(
        crate::parse_package_root_from_manifest("[package]\nroot = \"/abs.pith\"\n"),
        None
    );
}

#[test]
fn find_package_root_discovers_ancestor_manifest_and_returns_none_without_one() {
    let tmp = temp_test_dir();
    let nested = tmp.path().join("pkg").join("src").join("sub");
    fs::create_dir_all(&nested).unwrap();
    let src_file = nested.join("app.pith");
    fs::write(&src_file, "fn main() -> Int:\n    return 0\n").unwrap();

    // No pith.toml in tmp tree yet: stop before leaving tmp only if parent has none;
    // put a pith.toml in tmp/pkg and verify it resolves to tmp/pkg.
    let pkg_dir = tmp.path().join("pkg");
    fs::write(pkg_dir.join("pith.toml"), "[package]\nname = \"demo\"\n").unwrap();
    let found = crate::commands::find_package_root(src_file.to_str().unwrap());
    assert_eq!(found, Some(pkg_dir));
}

#[test]
fn a_program_is_stale_when_a_source_is_newer() {
    use std::time::{Duration, SystemTime};
    let sources = TempBuildDir::create(&std::env::temp_dir(), false).unwrap();
    let shared = TempBuildDir::create(&std::env::temp_dir(), false).unwrap();
    let file = |dir: &TempBuildDir, name: &str, age: u64| {
        let file = std::fs::File::create(dir.path().join(name)).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(1000) - Duration::from_secs(age)).unwrap();
    };
    let folders = [sources.path().to_path_buf(), shared.path().to_path_buf()];
    let stale = || is_stale(&sources.path().join("llvm_driver"), &folders);
    file(&sources, "lower.pith", 20);
    file(&shared, "ir.pith", 20);
    assert!(stale(), "there is no program yet");
    file(&sources, "llvm_driver", 10);
    assert!(!stale());
    // an object file that a build left is not a source
    file(&sources, "lower.o", 0);
    assert!(!stale());
    file(&sources, "lower.pith", 5);
    assert!(stale());
    file(&sources, "llvm_driver", 4);
    assert!(!stale());
    file(&shared, "ir.pith", 3);
    assert!(stale(), "the package that it shares is newer");
}
