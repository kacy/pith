//! Write what the backend makes of one IR file, for a comparison with the Pith
//! version: the handoff in DIR, and the modules in DIR/rust.
//!
//! usage: emit IR DIR [SHARDS]

use std::path::Path;
use std::{env, error, fs};

fn main() -> Result<(), Box<dyn error::Error>> {
    let args: Vec<String> = env::args().collect();
    let (ir, dir) = (fs::read_to_string(&args[1])?, Path::new(&args[2]));
    let shards = args.get(3).map_or(Ok(0), |n| n.parse())?;
    let rust = dir.join("rust");
    fs::create_dir_all(&rust)?;
    pith_backend_llvm::handoff(&ir, shards)?.write(&ir, dir)?;
    let mut plan = String::new();
    for (i, shard) in pith_backend_llvm::emit(&ir, shards)?.shards.iter().enumerate() {
        fs::write(rust.join(format!("{i}.ll")), &shard.text)?;
        plan.push_str(if shard.cheap { "cheap\n" } else { "full\n" });
    }
    fs::write(rust.join("modules.txt"), plan)?;
    Ok(())
}
