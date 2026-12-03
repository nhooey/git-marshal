#![forbid(unsafe_code)]

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "git-marshal",
    version,
    about = "Pull request sync, rewrite, close, single-commit restacking, and status tooling"
)]
struct Cli {}

fn main() {
    let _cli = Cli::parse();
}
