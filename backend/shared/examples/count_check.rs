//! Check the counts of one IR file with the Rust version, for a comparison with the
//! Pith version: the handoff for that goes in DIR, and the report to stdout.
//!
//! usage: count_check IR DIR [details]

use pith_backend_shared::count_check::{report, write_handoff};
use std::{env, error, fs, path::Path};

fn main() -> Result<(), Box<dyn error::Error>> {
    let args: Vec<String> = env::args().collect();
    let ir = fs::read_to_string(&args[1])?;
    write_handoff(&ir, Path::new(&args[2]))?;
    for line in report(&ir, args.get(3).is_some_and(|a| a == "details")) {
        println!("{line}");
    }
    Ok(())
}
