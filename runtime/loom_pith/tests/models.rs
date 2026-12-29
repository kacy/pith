//! Builds and runs each model in `models/`, first with the module as it is, and then with
//! wrong versions of it, which the model has to find. `make loom-check` runs this.
#![cfg(loom)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

/// An edit of a module that breaks its protocol, and the check of the model that finds it.
struct Wrong {
    what: &'static str,
    code: &'static str,
    instead: &'static str,
    found_by: &'static str,
}

#[test]
fn handle_table() {
    let wrong_versions = [
        Wrong {
            what: "a release in two steps",
            code: "    before := unsafe pith_atomic_add(record, -1)\n",
            instead: "    before := unsafe pith_atomic_load(record)\n    unsafe pith_atomic_store(record, before - 1)\n",
            found_by: "two calls and a close",
        },
        Wrong {
            what: "a hold that doesn't notice a close",
            code: "            seen := pith_atomic_compare_set(record, state, state.wrapping_add(1))\n",
            instead: "            pith_atomic_add(record, 1)\n            seen := state\n",
            found_by: "two calls and a close",
        },
        Wrong {
            what: "a close that lets the last call close the file at once",
            code: "state - LIVE + (if is_used: 1 else: 0)",
            instead: "state - LIVE",
            found_by: "two calls and a close",
        },
        Wrong {
            what: "a close that forgets one call that uses the file",
            code: "is_used := bit_and(state, USERS) != 0",
            instead: "is_used := bit_and(state, USERS) > 1",
            found_by: "a program that loses its input and its output",
        },
        Wrong {
            what: "a close in two steps",
            code: "            seen := pith_atomic_compare_set(record, state, state - LIVE + (if is_used: 1 else: 0))\n",
            instead: "            pith_atomic_add(record, (if is_used: 1 else: 0) - LIVE)\n            seen := state\n",
            found_by: "a call and two closes",
        },
        Wrong {
            what: "a close without its fence",
            code: "                pith_atomic_fence()\n                return State.Closing\n",
            instead: "                return State.Closing\n",
            found_by: "a wait and a close",
        },
        Wrong {
            what: "a shutdown without its fence",
            code: "        # as in `close`\n        pith_atomic_fence()\n",
            instead: "",
            found_by: "a wait and a shutdown",
        },
        Wrong {
            what: "a handle that is good for the next file",
            code: "bit_and(state, LIVE) != 0 and bit_shr(state, GENERATION_AT) == bit_shr(handle, GENERATION_AT)",
            instead: "bit_and(state, LIVE) != 0",
            found_by: "a call and the next file",
        },
        Wrong {
            what: "a limit that is read without a look at the state",
            code: "return if is_open_in(pith_atomic_load_relaxed(record), handle): value else: 0",
            instead: "return value",
            found_by: "a limit and the next file",
        },
        Wrong {
            what: "a limit that is written with no order",
            code: "        unsafe pith_atomic_store(record.offset(",
            instead: "        unsafe pith_atomic_store_relaxed(record.offset(",
            found_by: "a limit and the next file",
        },
        Wrong {
            what: "a limit that is read with no order",
            code: "        value := pith_atomic_load(record.offset(",
            instead: "        value := pith_atomic_load_relaxed(record.offset(",
            found_by: "a limit and the next file",
        },
        Wrong {
            what: "a new block that replaces another task's",
            code: "            block = pith_atomic_compare_set(place, 0, fresh.address())\n",
            instead: "            pith_atomic_store(place, fresh.address())\n",
            found_by: "two files in a new block",
        },
    ];
    check("handle_table", "runtime/handle_table.pith", &wrong_versions);
}

/// Run a model with a module of the standard library, and with each wrong version of it.
fn check(model: &str, module: &str, wrong_versions: &[Wrong]) {
    let source = fs::read_to_string(repository().join("std").join(module)).expect("the module");
    let output = build(model, module, &source).output().expect("the model");
    let report = String::from_utf8_lossy(&output.stdout);
    println!("{report}");
    assert!(output.status.success(), "{model}: {}", String::from_utf8_lossy(&output.stderr));

    for Wrong { what, code, instead, found_by } in wrong_versions {
        assert_eq!(source.matches(code).count(), 1, "{module} no longer has this once: {code}");
        let mut wrong = build(model, module, &source.replace(code, instead));
        // to find an error doesn't take the time that a full search does
        let output = wrong.env_remove("LOOM_MAX_PREEMPTIONS").output().expect("the model");
        let report = String::from_utf8_lossy(&output.stdout);
        let finds = |line: &str| line.starts_with("wrong in") && line.ends_with(found_by);
        let Some(found) = report.lines().find(|line| finds(line)) else {
            let errors = String::from_utf8_lossy(&output.stderr);
            panic!("{model}: \"{found_by}\" does not find {what}:\n{report}{errors}");
        };
        println!("{what}: {found}");
    }
}

fn repository() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

/// Build a model with this source of the module, for the caller to run.
fn build(model: &str, module: &str, source: &str) -> Command {
    let repository = repository().canonicalize().expect("the repository");
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let work = scratch.join(model);
    // a toolchain of its own, whose std has the module and the model
    let std = work.join("std");
    let _ = fs::remove_dir_all(&work);
    link_except(&repository.join("std"), &std, Path::new(module));
    let with_loom = |source: &str| source.replace("pith_atomic_", "pith_loom_");
    fs::write(std.join(module), with_loom(source)).expect("written");
    let model_source = concat!(env!("CARGO_MANIFEST_DIR"), "/models/");
    let model_source = fs::read_to_string(format!("{model_source}{model}.pith")).expect("the model");
    let main = std.join("loom_model.pith");
    fs::write(&main, with_loom(&model_source)).expect("written");

    // cargo puts the library next to this folder
    let library = scratch.with_file_name("release");
    let program = work.join("model");
    let built = Command::new(repository.join("target/release/pith"))
        .args(["build".as_ref(), main.as_os_str(), "-o".as_ref(), program.as_os_str()])
        .env("PITH_HOME", &work)
        .env("PITH_RUNTIME_LIB", repository.join("target/release/libpith_runtime.a"))
        .env("LIBRARY_PATH", &library)
        .output()
        .expect("pith");
    assert!(built.status.success(), "{model}:\n{}", String::from_utf8_lossy(&built.stderr));
    let mut run = Command::new(program);
    run.env("LD_LIBRARY_PATH", &library);
    run
}

/// Fill the directory `to` with links to what is in `from`, except for the file at this path
/// in it.
fn link_except(from: &Path, to: &Path, except: &Path) {
    fs::create_dir_all(to).expect("a directory");
    let mut parts = except.iter();
    let first = parts.next().expect("a path");
    for entry in fs::read_dir(from).expect("a directory") {
        let entry = entry.expect("an entry");
        let target = to.join(entry.file_name());
        if entry.file_name() != first {
            symlink(entry.path(), target).expect("a link");
        } else if entry.path().is_dir() {
            link_except(&entry.path(), &target, parts.as_path());
        }
    }
}
