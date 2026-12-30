use clap::Parser;

#[derive(Parser)]
#[command(name = "stack", version, about = env!("CARGO_PKG_DESCRIPTION"))]
struct Cli {}

/// A parent that ignores SIGCHLD would otherwise make every wait for a child fail.
fn wait_for_children() {
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
}

fn main() {
    wait_for_children();
    Cli::parse();
}
