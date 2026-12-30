use clap::Parser;

#[derive(Parser)]
#[command(name = "stack", version, about = env!("CARGO_PKG_DESCRIPTION"))]
struct Cli {}

fn main() {
    Cli::parse();
}
