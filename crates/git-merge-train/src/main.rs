#![forbid(unsafe_code)]

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "git-merge-train",
    version,
    about = "Multi-repository merge train planner, combined tester, and resumable landing runner"
)]
struct Cli {}

fn main() {
    let _cli = Cli::parse();
}
